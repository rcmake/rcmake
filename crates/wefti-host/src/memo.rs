//! A configure-scoped cache for filesystem queries.

#![forbid(unsafe_code)]

#[cfg(all(test, unix))]
mod cache_tests;
mod scope;
mod store;

use core::time::Duration;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::{
    CopyOptions, DirEntry, FileKind, FileLockGuard, FileTime, Follow, GracefulTimeout, Host,
    HostError, HostResult, Metadata, RunOutput, RunRequest, Stream, WriteMode, WriteScope,
};
use scope::{Affected, Dirs, Identity, ScopeState};
use store::{Canonical, Listing, Peek, Stamp, Stat, Store, Value};

/// Counts of cache operations since the adapter was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoStats {
    /// Queries answered from the cache.
    pub hits: u64,
    /// Queries that called the base host, including queries during a process, and
    /// listings that the adapter read on its own account.
    pub misses: u64,
    /// Filesystem mutation, lock, and process calls that invalidated cached queries.
    pub invalidations: u64,
}

/// The largest listing that the adapter reads on its own account.
const MAX_DIRECTORY_NAMES: usize = 4096;
/// The not-found misses in one directory after which the adapter lists it.
const LIST_AFTER_MISSES: u8 = 8;
/// The distinct canonical queries in one directory after which the adapter lists it.
const LIST_AFTER_CANONICAL: u8 = 2;
/// The largest number of directories that have a miss count.
const MAX_COUNTED_DIRECTORIES: usize = 4096;
/// The largest number of path components that a canonical query composes.
const MAX_COMPOSED_DEPTH: u8 = 64;
/// The marker for a directory that is too large to list.
const NEVER_LIST: u8 = u8::MAX;

/// Fewest paths in a [`Host::set_times_each`] batch that make one change of unknown
/// effect, in place of one change for each path.
const BATCH_CHANGE_PATHS: usize = 32;

/// Return the identity of a regular file, which an in-place write keeps.
fn regular_file(metadata: &Metadata) -> Option<Identity> {
    (metadata.kind == FileKind::File)
        .then(|| Identity::of(metadata))
        .flatten()
}

/// Return `true` for a filesystem that can expose names that are absent from a listing.
fn unlisted_filesystem(path: &Path) -> bool {
    ["/proc", "/dev", "/sys", "/net"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn negative_leaf(path: &Path) -> Option<(&Path, &[u8])> {
    if !cfg!(unix) || !path.is_absolute() {
        return None;
    }
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.len() >= 1024 || raw.ends_with(b"/") || raw.ends_with(b"/.") || raw.ends_with(b"/..") {
        return None;
    }
    let name = path.file_name()?.as_encoded_bytes();
    (name.is_ascii() && !name.contains(&0)).then_some((path.parent()?, name))
}

#[derive(Default)]
struct Cache {
    store: Store,
    /// The number of changes that no scope bounds. Results from an earlier
    /// epoch need a new check.
    epoch: u64,
    generation: u64,
    active_changes: usize,
    /// The active changes that are confined processes.
    active_confined: usize,
    tracked: BTreeMap<PathBuf, Tracked>,
    /// Not-found misses by directory.
    misses: HashMap<OsString, u8>,
    /// Canonical misses by directory.
    canonical_misses: HashMap<OsString, u8>,
    /// Directory identity chains for path-scoped invalidation.
    dirs: Dirs,
    /// The number of changes that started, which identifies each change.
    started: u64,
    /// The number of changes with unknown effects that started. A change that
    /// sees this number increase must not put its state back.
    cleared: u64,
}

/// Cached state that a change takes out of the cache while it runs without the lock.
#[derive(Default)]
struct Taken {
    store: Store,
    tracked: BTreeMap<PathBuf, Tracked>,
    dirs: Dirs,
}

/// The generation of one tracked canonical path.
struct Tracked {
    revision: u64,
    /// The objects that the path and its subtree depend on.
    scope: ScopeState,
}

/// The possible effect of one host operation.
#[derive(Clone, Copy)]
enum Effect<'a> {
    /// An unknown handle changed any path. Every query leaves the cache.
    Unknown,
    /// A process or a lock holder can change any path.
    Global,
    /// The operation changes only these names and the objects that they name.
    /// Queries that depend on none of these objects stay in the cache.
    Names(&'a [&'a Path]),
    /// The operation removes this directory and everything below it.
    Tree(&'a Path),
    /// A process can write only these paths and everything below them.
    Confined(&'a [&'a Path]),
}

/// Add every record of `source` to `target`, and give shared paths a new scope.
fn merge_tracked(target: &mut BTreeMap<PathBuf, Tracked>, source: BTreeMap<PathBuf, Tracked>) {
    if target.is_empty() {
        *target = source;
        return;
    }
    for (path, tracked) in source {
        match target.entry(path) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(tracked);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let current = slot.get_mut();
                current.revision = current.revision.max(tracked.revision);
                current.scope = ScopeState::Pending;
            }
        }
    }
}

fn advance_all(tracked: &mut BTreeMap<PathBuf, Tracked>, generation: u64) {
    for entry in tracked.values_mut() {
        entry.revision = generation;
        entry.scope = ScopeState::Pending;
    }
}

/// Count one more miss in `dir`, and return the count.
fn count_miss(counts: &mut HashMap<OsString, u8>, dir: &OsStr) -> u8 {
    if counts.len() >= MAX_COUNTED_DIRECTORIES && !counts.contains_key(dir) {
        counts.clear();
    }
    let count = counts.entry(dir.to_owned()).or_default();
    *count = count.saturating_add(1);
    *count
}

impl Cache {
    /// Move the cached state out of the cache. Clear the listing miss counters.
    fn take(&mut self) -> Taken {
        // A directory that changes often must not be listed again after each change.
        self.misses.clear();
        self.canonical_misses.clear();
        Taken {
            store: std::mem::take(&mut self.store),
            tracked: std::mem::take(&mut self.tracked),
            dirs: std::mem::take(&mut self.dirs),
        }
    }

    /// End the current epoch, so that every cached result needs a new check.
    fn new_epoch(&mut self) {
        self.epoch += 1;
        self.dirs.clear();
    }

    /// Return `true` while no change can be in progress below a cached result.
    fn quiet(&self) -> bool {
        self.active_changes == 0
    }

    /// Return `true` if no change is active and the cache holds nothing that a
    /// change must remove.
    fn idle(&self) -> bool {
        self.quiet() && self.store.is_empty() && self.tracked.is_empty()
    }
}

/// The state of the cache before one base query.
#[derive(Clone, Copy)]
struct Token {
    generation: u64,
    /// A time before the query.
    born: FileTime,
}

/// Caches metadata, directory listings, and canonical paths for one configure.
///
/// The cache stores successes and not-found results within fixed entry and byte
/// limits, and evicts the values that no query read lately. A directory listing
/// also answers queries for names that it does not hold, and gives canonical
/// paths for the names that it holds.
///
/// A filesystem change through this adapter removes the queries that depend on a
/// changed object. The device and inode of each object identify it, so aliases
/// of one object compare equal. A recursive removal or a confined process also
/// removes the queries below its paths, and keeps the others.
///
/// Another process or a file lock can change any path. After one, cached
/// metadata goes to the base again. A listing or a not-found result answers
/// again only if its directory did not change. Queries bypass the cache while
/// a change is active.
///
/// Use a new adapter when the base can change through another handle.
/// Cached metadata reflects the access time at the time of the base query.
pub struct MemoHost<H: Host + ?Sized> {
    base: Arc<H>,
    cache: RwLock<Cache>,
    hits: AtomicU64,
    misses: AtomicU64,
    invalidations: AtomicU64,
    sdk_epoch: AtomicU64,
    /// Set after the base returns the usual not-found error, so that a listing
    /// can give the same error for an absent name.
    usual_not_found: AtomicBool,
    measure: bool,
}

impl<H: Host> MemoHost<H> {
    /// Wrap an owned host with an empty cache.
    #[must_use]
    pub fn new(base: H) -> Self {
        Self::from_shared(Arc::new(base))
    }
}

impl<H: Host + ?Sized> MemoHost<H> {
    /// Wrap a shared host, including a shared trait object, with an empty cache.
    #[must_use]
    pub fn from_shared(base: Arc<H>) -> Self {
        let measure = base
            .env_get(b"WEFTI_MEASURE_MEMO")
            .is_some_and(|value| value == "1");
        Self {
            base,
            cache: RwLock::default(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
            sdk_epoch: AtomicU64::new(0),
            usual_not_found: AtomicBool::new(false),
            measure,
        }
    }

    /// Return the host that this adapter wraps. Queries through it bypass the cache.
    #[must_use]
    pub fn base(&self) -> &Arc<H> {
        &self.base
    }

    /// Return the current cache counters.
    #[must_use]
    pub fn stats(&self) -> MemoStats {
        MemoStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
        }
    }

    /// Return the generation for a canonical path while no change is active.
    ///
    /// Changes to intersecting paths and calls that can change any path invalidate
    /// the generation. The bounded table returns no generation when full.
    pub fn stable_generation_for(&self, path: &Path) -> Option<u64> {
        if !scope::is_absolute(self.base.as_ref(), path)
            || path.as_os_str().as_encoded_bytes().len() > 4096
        {
            return None;
        }
        let mut cache = self.write_cache();
        if cache.active_changes != 0 {
            return None;
        }
        if let Some(tracked) = cache.tracked.get(path) {
            return Some(tracked.revision);
        }
        if cache.tracked.len() >= 2048 {
            return None;
        }
        let generation = cache.generation;
        cache.tracked.insert(
            path.to_owned(),
            Tracked {
                revision: generation,
                scope: ScopeState::Pending,
            },
        );
        Some(generation)
    }

    /// Return the generation for a protected canonical SDK directory.
    ///
    /// Child processes with the same permissions preserve this generation. The caller
    /// must prove that every directory in its listing is also protected.
    /// Check the root directory's identity when using a retained listing.
    /// A process can replace the root through a writable parent directory.
    pub fn stable_sdk_generation_for(&self, path: &Path) -> Option<u64> {
        let uid = self.base.effective_uid()?;
        if uid == 0 || !path.is_absolute() || !self.base.directory_times_track_names() {
            return None;
        }
        let epoch = self.sdk_epoch.load(Ordering::Acquire);
        if self
            .base
            .metadata_fresh(path, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::Dir && meta.immutable_for(Some(uid)))
            && self.base.write_access_denied(path)
            && self.sdk_epoch.load(Ordering::Acquire) == epoch
        {
            Some(epoch)
        } else {
            None
        }
    }

    /// Invalidate queries after changes made through another host handle.
    pub fn clear(&self) {
        self.sdk_epoch.fetch_add(1, Ordering::AcqRel);
        drop(self.begin_change(Effect::Unknown));
    }

    fn read_cache(&self) -> RwLockReadGuard<'_, Cache> {
        self.cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_cache(&self) -> RwLockWriteGuard<'_, Cache> {
        self.cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Answer a query from the cache, after the directory checks that it needs.
    fn answer<T>(&self, peek: impl Fn(&Cache) -> Peek<T>) -> Option<T> {
        // One check can make one directory current. A not-found answer from a
        // listing can need a second one.
        for _ in 0..3 {
            let dir = {
                let cache = self.read_cache();
                // A change can be in progress on another thread. Use no cached
                // answer until it completes.
                if !cache.quiet() {
                    return None;
                }
                match peek(&cache) {
                    Peek::Hit(value) => return Some(value),
                    Peek::Miss => return None,
                    Peek::Stale(dir) => dir,
                }
            };
            self.revalidate(&dir);
        }
        None
    }

    /// Compare a directory with the state that it had before the epoch ended.
    fn revalidate(&self, dir: &Arc<OsStr>) {
        let generation = self.read_cache().generation;
        let current = self
            .base
            .metadata_fresh(Path::new(dir), Follow::Yes)
            .ok()
            .as_ref()
            .and_then(Stamp::of);
        let mut cache = self.write_cache();
        if cache.generation == generation && cache.quiet() {
            let epoch = cache.epoch;
            cache.store.revalidate(dir, current, epoch);
        }
    }

    /// Return the state to check a base query against, if its result can stay.
    fn begin_query(&self) -> Option<Token> {
        let generation = {
            let cache = self.read_cache();
            cache.quiet().then_some(cache.generation)?
        };
        Some(Token {
            generation,
            born: self.base.now(),
        })
    }

    /// Store results if no change happened since the query started.
    fn publish(&self, token: Option<Token>, store: impl FnOnce(&mut Store, FileTime, u64)) {
        let Some(token) = token else {
            return;
        };
        let mut cache = self.write_cache();
        if cache.generation == token.generation && cache.quiet() {
            let epoch = cache.epoch;
            store(&mut cache.store, token.born, epoch);
        }
    }

    fn publish_stat(
        &self,
        token: Option<Token>,
        path: &Path,
        follow: Follow,
        result: &HostResult<Metadata>,
        linked: bool,
    ) {
        let Some(stat) = Stat::new(path, result) else {
            return;
        };
        if matches!(stat, Stat::Missing) {
            self.usual_not_found.store(true, Ordering::Relaxed);
        }
        let value = match follow {
            Follow::Yes => Value::Follow(stat),
            Follow::No => Value::NoFollow(stat),
        };
        self.publish(token, |store, born, epoch| {
            store.insert(path, value, linked, born, epoch);
        });
    }

    fn publish_listing(
        &self,
        token: Option<Token>,
        dir: &Path,
        result: &HostResult<Vec<DirEntry>>,
    ) {
        if let Some(listing) = Listing::new(result) {
            self.publish(token, |store, born, epoch| {
                store.insert_listing(dir.as_os_str(), listing, born, epoch);
            });
        }
    }

    /// Answer a query for a name that the listing of its directory does not hold.
    fn absent(&self, path: &Path) -> Option<HostError> {
        if !self.usual_not_found.load(Ordering::Relaxed) {
            return None;
        }
        let (parent, name) = negative_leaf(path)?;
        let ask = || {
            self.answer(
                |cache| match cache.store.peek_listing(parent.as_os_str(), cache.epoch) {
                    Peek::Hit(listing) if listing.searchable() && listing.lacks(name) => {
                        Peek::Hit(listing.complete())
                    }
                    Peek::Hit(_) | Peek::Miss => Peek::Miss,
                    Peek::Stale(dir) => Peek::Stale(dir),
                },
            )
        };
        let complete = match ask()? {
            Some(complete) => complete,
            None => {
                let complete = self.lists_every_name(parent);
                let cache = self.read_cache();
                if let Peek::Hit(listing) =
                    cache.store.peek_listing(parent.as_os_str(), cache.epoch)
                {
                    listing.set_complete(complete);
                }
                complete
            }
        };
        complete.then(|| crate::error::SyntheticError::NotFound.at(Some(path)))
    }

    /// Return `false` if the directory can hold names that its listing omits.
    fn lists_every_name(&self, dir: &Path) -> bool {
        !unlisted_filesystem(dir)
            && self
                .canonical(dir, 0)
                .is_ok_and(|real| !unlisted_filesystem(&real))
    }

    /// Count a not-found miss. On the eighth miss in a directory, list it, so
    /// that later misses there need no query.
    fn count_not_found(&self, path: &Path, error: &HostError) {
        if *error != crate::error::SyntheticError::NotFound.at(Some(path)) {
            return;
        }
        let Some((parent, _)) = negative_leaf(path) else {
            return;
        };
        {
            let mut cache = self.write_cache();
            if !cache.quiet()
                || count_miss(&mut cache.misses, parent.as_os_str()) != LIST_AFTER_MISSES
            {
                return;
            }
        }
        // List the directory without the guard, so that other readers can proceed.
        self.fetch_listing(parent);
    }

    /// Return `true` if a listing of `dir` is cached after this call. Read at
    /// most a bounded number of names.
    fn fetch_listing(&self, dir: &Path) -> bool {
        let cached = || {
            self.answer(
                |cache| match cache.store.peek_listing(dir.as_os_str(), cache.epoch) {
                    Peek::Hit(listing) => Peek::Hit(listing.result().is_ok()),
                    Peek::Miss => Peek::Miss,
                    Peek::Stale(dir) => Peek::Stale(dir),
                },
            )
        };
        if let Some(listed) = cached() {
            return listed;
        }
        if unlisted_filesystem(dir) {
            return false;
        }
        let token = self.begin_query();
        if token.is_none() {
            return false;
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        match self.base.read_dir_bounded(dir, MAX_DIRECTORY_NAMES) {
            Ok((entries, false)) => {
                self.publish_listing(token, dir, &Ok(entries));
                true
            }
            Ok((_, true)) => {
                self.write_cache()
                    .canonical_misses
                    .insert(dir.as_os_str().to_owned(), NEVER_LIST);
                false
            }
            Err(_) => false,
        }
    }

    /// Return the canonical path, from the cache if possible.
    fn canonical(&self, path: &Path, depth: u8) -> HostResult<PathBuf> {
        if let Some(result) = self.answer(|cache| cache.store.peek_canonical(path, cache.epoch)) {
            return result;
        }
        self.resolve_canonical(path, depth).0
    }

    /// Resolve a path that has no cached canonical path. Also return `true` if
    /// the cache gave the answer without a base query for the path.
    fn resolve_canonical(&self, path: &Path, depth: u8) -> (HostResult<PathBuf>, bool) {
        let token = self.begin_query();
        if let Some(real) = self.compose_canonical(path, depth) {
            let result = Ok(real);
            if let Some(value) = Canonical::new(path, &result) {
                self.publish(token, |store, born, epoch| {
                    store.insert(path, Value::Canonical(value), false, born, epoch);
                });
            }
            return (result, true);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let result = self.base.canonicalize(path);
        if let Some(value) = Canonical::new(path, &result) {
            // An answer in the same spelling proves that no component is a link.
            let same = matches!(value, Canonical::Same);
            self.publish(token, |store, born, epoch| {
                store.insert(path, Value::Canonical(value), !same, born, epoch);
                if !same || !cfg!(unix) {
                    return;
                }
                // Then every ancestor is canonical too.
                for ancestor in path.ancestors().skip(1) {
                    if ancestor.parent().is_none()
                        || matches!(store.peek_canonical(ancestor, epoch), Peek::Hit(_))
                    {
                        break;
                    }
                    store.insert(
                        ancestor,
                        Value::Canonical(Canonical::Same),
                        false,
                        born,
                        epoch,
                    );
                }
            });
        }
        (result, false)
    }

    /// Return the kind that the listing of the parent of `path` gives for the
    /// exact name, `Some(None)` if the listing does not hold the exact name, or
    /// `None` if no listing that permits a search is cached.
    fn listed_kind(&self, path: &Path) -> Option<Option<FileKind>> {
        if !cfg!(unix) || !scope::plain(self.base.as_ref(), path) {
            return None;
        }
        let parent = path.parent()?;
        let name = path.file_name()?.as_encoded_bytes();
        if unlisted_filesystem(parent) {
            return None;
        }
        self.answer(
            |cache| match cache.store.peek_listing(parent.as_os_str(), cache.epoch) {
                Peek::Hit(listing) if listing.searchable() => Peek::Hit(listing.kind_of(name)),
                Peek::Hit(_) | Peek::Miss => Peek::Miss,
                Peek::Stale(dir) => Peek::Stale(dir),
            },
        )
    }

    /// Build a canonical path from the canonical directory and the exact name in
    /// its listing, which needs no query for a name that is not a link.
    fn compose_canonical(&self, path: &Path, depth: u8) -> Option<PathBuf> {
        if !cfg!(unix) || depth >= MAX_COMPOSED_DEPTH || !scope::plain(self.base.as_ref(), path) {
            return None;
        }
        let parent = path.parent()?;
        let name = path.file_name()?;
        let listed = self
            .answer(
                |cache| match cache.store.peek_listing(parent.as_os_str(), cache.epoch) {
                    Peek::Hit(_) => Peek::Hit(()),
                    Peek::Miss => Peek::Miss,
                    Peek::Stale(dir) => Peek::Stale(dir),
                },
            )
            .is_some();
        if !listed {
            // One query for a directory costs less than its listing.
            let count = {
                let mut cache = self.write_cache();
                match cache.canonical_misses.get(parent.as_os_str()) {
                    Some(&NEVER_LIST) => NEVER_LIST,
                    _ => count_miss(&mut cache.canonical_misses, parent.as_os_str()),
                }
            };
            if count < LIST_AFTER_CANONICAL || count == NEVER_LIST || !self.fetch_listing(parent) {
                return None;
            }
        }
        let kind =
            self.answer(
                |cache| match cache.store.peek_listing(parent.as_os_str(), cache.epoch) {
                    Peek::Hit(listing) => listing
                        .kind_of(name.as_encoded_bytes())
                        .filter(|_| listing.searchable())
                        .map_or(Peek::Miss, Peek::Hit),
                    Peek::Miss => Peek::Miss,
                    Peek::Stale(dir) => Peek::Stale(dir),
                },
            )?;
        if !matches!(kind, FileKind::File | FileKind::Dir) {
            return None;
        }
        let real = self.canonical(parent, depth + 1).ok()?;
        (!unlisted_filesystem(&real)).then(|| real.join(name))
    }

    /// Begin an in-place content change to an existing regular file with identity `id`.
    ///
    /// Evicts only cached metadata entries referencing `id` (including hard links,
    /// symlink targets, and aliased parent directories) without a scan of other
    /// records. Advances all tracked generations so tracked roots that contain
    /// uncached hard links or symlinked subdirectories to `id` never observe stale
    /// generations. Leaves `ends_epoch = true` until the caller verifies after the
    /// write that `path` (`Follow::No`) still resolves to the same regular-file
    /// identity.
    fn begin_in_place_file_change(&self, id: Identity) -> ActiveChange<'_, H> {
        let overlap = {
            let mut cache = self.write_cache();
            cache.generation = cache.generation.wrapping_add(1);
            cache.started = cache.started.wrapping_add(1);
            let overlap = cache.active_changes != cache.active_confined;
            cache.active_changes += 1;
            let generation = cache.generation;
            if overlap {
                cache.new_epoch();
            } else {
                cache.store.evict_object(id);
            }
            advance_all(&mut cache.tracked, generation);
            overlap
        };
        ActiveChange {
            host: self,
            ends_epoch: !overlap,
            confined: false,
        }
    }

    fn write_with(
        &self,
        p: &Path,
        mode: WriteMode,
        op: impl FnOnce() -> HostResult<()>,
    ) -> HostResult<()> {
        // Without cached state, the check for an in-place write costs more than
        // the epoch that it keeps.
        if mode == WriteMode::CreateNew || self.read_cache().idle() {
            let _change = self.begin_change_for(&[p]);
            return op();
        }
        // Only direct regular files (`Follow::No`) may take the in-place path:
        // replacing a symlink with its own target preserves `Follow::Yes` identity
        // while changing `Follow::No` and removing the target name from `read_dir`.
        let Some(before_id) = self
            .base
            .metadata_fresh(p, Follow::No)
            .ok()
            .and_then(|meta| regular_file(&meta))
        else {
            let _change = self.begin_change_for(&[p]);
            return op();
        };
        let mut change = self.begin_in_place_file_change(before_id);
        let result = op();
        if change.ends_epoch {
            let same_file = self
                .base
                .metadata_fresh(p, Follow::No)
                .ok()
                .and_then(|meta| regular_file(&meta))
                == Some(before_id);
            if same_file {
                change.ends_epoch = false;
            }
        }
        result
    }

    fn begin_change_for(&self, paths: &[&Path]) -> ActiveChange<'_, H> {
        self.begin_change(Effect::Names(paths))
    }

    /// Return the change for a process that can write only inside `scope`.
    fn begin_process<'a>(&'a self, scope: WriteScope<'_>) -> ActiveChange<'a, H> {
        if scope.0.is_empty() {
            self.begin_change(Effect::Global)
        } else {
            self.begin_change(Effect::Confined(scope.0))
        }
    }

    /// Start a change. Queries bypass the cache until the change ends.
    ///
    /// The change takes the cached state out of the cache, so that it can query
    /// the base without the lock. It removes what it can affect. If it cannot
    /// bound its effects, or another change that is not a confined process is
    /// active, it ends the epoch.
    fn begin_change(&self, effect: Effect<'_>) -> ActiveChange<'_, H> {
        let confined = matches!(effect, Effect::Confined(_));
        let (ticket, cleared, generation, epoch, overlap, mut taken) = {
            let mut cache = self.write_cache();
            cache.generation = cache.generation.wrapping_add(1);
            cache.started = cache.started.wrapping_add(1);
            if matches!(effect, Effect::Unknown) {
                cache.cleared = cache.cleared.wrapping_add(1);
            }
            // Confined processes write only below paths whose queries are gone.
            let overlap = if confined {
                cache.active_changes != cache.active_confined
            } else {
                cache.active_changes != 0
            };
            cache.active_changes += 1;
            cache.active_confined += usize::from(confined);
            (
                cache.started,
                cache.cleared,
                cache.generation,
                cache.epoch,
                overlap,
                cache.take(),
            )
        };
        let base = self.base.as_ref();
        let Taken {
            store,
            tracked,
            dirs,
        } = &mut taken;
        let tree;
        let paths: &[&Path] = match effect {
            Effect::Unknown | Effect::Global => &[],
            Effect::Names(paths) | Effect::Confined(paths) => paths,
            Effect::Tree(path) => {
                tree = [path];
                &tree
            }
        };
        // Find the affected objects before the change. Unknown identities
        // give `None`, which ends the epoch. Without cached state, nothing needs
        // the effects, and the new epoch costs nothing.
        let affected = match effect {
            _ if overlap || paths.is_empty() => None,
            _ if store.is_empty() && tracked.is_empty() => None,
            Effect::Unknown | Effect::Global => None,
            Effect::Names(_) => paths
                .iter()
                .map(|path| dirs.affected(base, path))
                .collect::<Option<Vec<_>>>()
                .map(Affected::merge),
            Effect::Tree(_) | Effect::Confined(_) => paths
                .iter()
                .map(|path| dirs.affected_tree(base, path))
                .collect::<Option<Vec<_>>>()
                .map(Affected::merge),
        };
        // A declared write scope does not prove where links and hard links
        // lead, so a confined process gives every tracked path a new generation.
        let tracked_effect = affected.as_ref().filter(|_| !confined);
        if !tracked.is_empty() {
            let canonical: Option<Vec<_>> = if tracked_effect.is_some() {
                paths.iter().map(|path| self.change_path(path)).collect()
            } else {
                None
            };
            for (root, entry) in tracked.iter_mut() {
                let overlaps = |path: &Path| path.starts_with(root) || root.starts_with(path);
                let changed = tracked_effect.is_none_or(|affected| {
                    paths.iter().any(|path| overlaps(path))
                        || canonical
                            .as_ref()
                            .is_none_or(|paths| paths.iter().any(|path| overlaps(path)))
                        || !entry.scope.survives(dirs, base, root, affected, true)
                });
                if changed {
                    entry.revision = generation;
                    entry.scope = ScopeState::Pending;
                }
            }
        }
        match (effect, &affected) {
            // Keep no query after changes that this adapter did not see.
            (Effect::Unknown, _) => {}
            (_, Some(affected)) => {
                store.retain_unaffected(base, dirs, affected, epoch);
                dirs.retain_unaffected(affected);
            }
            (_, None) => store.stamp(base),
        }
        let mut cache = self.write_cache();
        let raced = cache.started != ticket;
        // A change with unknown effects started while this change held the
        // state. It could not remove anything from the state, so drop all of it.
        let cleared = cache.cleared != cleared;
        if !matches!(effect, Effect::Unknown) && !cleared {
            cache.store = taken.store;
        }
        cache.dirs = taken.dirs;
        // Another change can have started while this one held the state.
        if raced {
            let generation = cache.generation;
            advance_all(&mut taken.tracked, generation);
        }
        merge_tracked(&mut cache.tracked, taken.tracked);
        if raced || affected.is_none() {
            cache.new_epoch();
        }
        drop(cache);
        ActiveChange {
            host: self,
            ends_epoch: false,
            confined,
        }
    }

    fn change_path(&self, path: &Path) -> Option<PathBuf> {
        for parent in path.ancestors().take(64) {
            match self.base.canonicalize(parent) {
                Ok(root) => return Some(root.join(path.strip_prefix(parent).ok()?)),
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        None
    }
}

impl<H: Host + ?Sized> Drop for MemoHost<H> {
    fn drop(&mut self) {
        if self.measure {
            let MemoStats {
                hits,
                misses,
                invalidations,
            } = self.stats();
            self.base.write_out(
                Stream::Stderr,
                format!(
                    "WEFTI_MEASURE_MEMO hits={hits} misses={misses} invalidations={invalidations}\n"
                )
                .as_bytes(),
            );
        }
    }
}

struct ActiveChange<'a, H: Host + ?Sized> {
    host: &'a MemoHost<H>,
    /// The change did something that its start did not account for.
    ends_epoch: bool,
    confined: bool,
}

impl<H: Host + ?Sized> Drop for ActiveChange<'_, H> {
    fn drop(&mut self) {
        let mut cache = self.host.write_cache();
        let next_generation = cache.generation.wrapping_add(1);
        if self.ends_epoch {
            cache.new_epoch();
            advance_all(&mut cache.tracked, next_generation);
        }
        cache.active_changes -= 1;
        cache.active_confined -= usize::from(self.confined);
        cache.generation = next_generation;
        self.host.invalidations.fetch_add(1, Ordering::Relaxed);
    }
}

impl<H: Host + ?Sized> Host for MemoHost<H> {
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        if let Some(result) = self.answer(|cache| cache.store.peek_stat(p, follow, cache.epoch)) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return result;
        }
        if let Some(error) = self.absent(p) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Err(error);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let token = self.begin_query();
        // On Unix, `lstat` answers both modes for a path that is not a link.
        let first = if cfg!(unix) { Follow::No } else { follow };
        let result = self.base.metadata(p, first);
        self.publish_stat(
            token,
            p,
            first,
            &result,
            !cfg!(unix) && first == Follow::Yes,
        );
        let result = match result {
            Ok(link) if first != follow && link.kind == FileKind::Symlink => {
                let target = self.base.metadata(p, follow);
                self.publish_stat(token, p, follow, &target, true);
                target
            }
            result => result,
        };
        if let Err(error) = &result {
            self.count_not_found(p, error);
        }
        result
    }

    fn entry_kind(&self, p: &Path, follow: Follow) -> HostResult<FileKind> {
        if let Some(result) = self.answer(|cache| cache.store.peek_stat(p, follow, cache.epoch)) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return result.map(|meta| meta.kind);
        }
        match self.listed_kind(p) {
            // `stat` must follow the link to find the kind of its target.
            Some(Some(FileKind::Symlink)) if follow == Follow::Yes => {}
            // Without a link, `stat` and `lstat` give the same kind.
            Some(Some(kind)) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(kind);
            }
            Some(None) => {
                if let Some(error) = self.absent(p) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Err(error);
                }
            }
            None => {}
        }
        self.metadata(p, follow).map(|meta| meta.kind)
    }

    fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()> {
        self.write_with(p, mode, || self.base.write(p, data, mode))
    }

    fn read_regular(&self, p: &Path, limit: u64) -> HostResult<Vec<u8>> {
        self.base.read_regular(p, limit)
    }

    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
        let cached =
            self.answer(
                |cache| match cache.store.peek_listing(p.as_os_str(), cache.epoch) {
                    Peek::Hit(listing) => Peek::Hit(listing.result()),
                    Peek::Miss => Peek::Miss,
                    Peek::Stale(dir) => Peek::Stale(dir),
                },
            );
        if let Some(result) = cached {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return result;
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let token = self.begin_query();
        let result = self.base.read_dir(p);
        self.publish_listing(token, p, &result);
        result
    }

    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        // A bounded listing is a fresh observation: callers use it to enforce entry limits and
        // to detect external changes, so a cached full listing must not answer it.
        self.base.read_dir_bounded(p, limit)
    }

    fn create_dir_all(&self, p: &Path) -> HostResult<()> {
        let before = self
            .base
            .metadata_fresh(p, Follow::Yes)
            .ok()
            .filter(|meta| meta.kind == FileKind::Dir && meta.ino != 0)
            .map(|meta| (meta.dev, meta.ino));
        if let Some(before_id) = before {
            let ticket = {
                let cache = self.read_cache();
                (cache.active_changes == 0).then_some(cache.started)
            };
            if let Some(ticket) = ticket {
                let result = self.base.create_dir_all(p);
                let unchanged = self
                    .base
                    .metadata_fresh(p, Follow::Yes)
                    .ok()
                    .filter(|meta| meta.kind == FileKind::Dir && meta.ino != 0)
                    .is_some_and(|meta| (meta.dev, meta.ino) == before_id);
                let no_concurrent_change = {
                    let cache = self.read_cache();
                    cache.active_changes == 0 && cache.started == ticket
                };
                if unchanged && no_concurrent_change {
                    return result;
                }
                drop(self.begin_change(Effect::Global));
                return result;
            }
        }
        let _change = self.begin_change_for(&[p]);
        self.base.create_dir_all(p)
    }

    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.base.metadata_fresh(p, follow)
    }

    fn write_access_denied(&self, p: &Path) -> bool {
        self.base.write_access_denied(p)
    }

    fn open_read_with_metadata(
        &self,
        p: &Path,
    ) -> HostResult<(Box<dyn crate::ReadSeek + '_>, Option<Metadata>)> {
        self.base.open_read_with_metadata(p)
    }

    fn directory_times_track_names(&self) -> bool {
        self.base.directory_times_track_names()
    }

    fn canonicalize_fresh(&self, p: &Path) -> HostResult<PathBuf> {
        self.base.canonicalize_fresh(p)
    }

    fn release_cache(&self) {
        self.clear();
    }

    fn path_on_disk(&self, p: &Path) -> PathBuf {
        self.base.path_on_disk(p)
    }

    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.create_private_dir(p)
    }

    fn remove_file(&self, p: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.remove_file(p)
    }

    fn remove_dir(&self, p: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.remove_dir(p)
    }

    fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
        // Removal of a subtree changes the link counts of hard links outside it.
        let _change = self.begin_change(Effect::Tree(p));
        self.base.remove_dir_all(p)
    }

    fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[from, to]);
        self.base.rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[from, to]);
        self.base.rename_noreplace(from, to)
    }

    fn lock_file(
        &self,
        path: &Path,
        timeout: Option<Duration>,
    ) -> HostResult<Box<dyn FileLockGuard>> {
        // Another process can change any file before it releases the lock.
        let _change = self.begin_change(Effect::Global);
        self.base.lock_file(path, timeout)
    }

    fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()> {
        self.write_with(to, WriteMode::Truncate, || {
            self.base.copy_file(from, to, opts)
        })
    }

    fn symlink(&self, target: &Path, link: &Path) -> HostResult<()> {
        let _change = self.begin_change_for(&[link]);
        self.base.symlink(target, link)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()> {
        // A new link changes the link count of the source object.
        let _change = self.begin_change_for(&[src, dst]);
        self.base.hard_link(src, dst)
    }

    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
        if let Some(result) = self.answer(|cache| cache.store.peek_canonical(p, cache.epoch)) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return result;
        }
        if let Some(error) = self.absent(p) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Err(error);
        }
        let (result, composed) = self.resolve_canonical(p, 0);
        if composed {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(error) = &result {
            self.count_not_found(p, error);
        }
        result
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.set_permissions(p, mode)
    }

    fn set_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.set_times(p, atime, mtime)
    }

    fn set_times_each(
        &self,
        paths: &[&Path],
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> Vec<HostResult<()>> {
        if paths.len() < BATCH_CHANGE_PATHS {
            return paths
                .iter()
                .map(|path| self.set_times(path, atime, mtime))
                .collect();
        }
        // The effects of each path cost one resolution, so a large batch is one
        // change that drops the cached state, as `clear` does.
        let _change = self.begin_change(Effect::Unknown);
        paths
            .iter()
            .map(|path| self.base.set_times(path, atime, mtime))
            .collect()
    }

    fn set_symlink_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        let _change = self.begin_change_for(&[p]);
        self.base.set_symlink_times(p, atime, mtime)
    }

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run(req, on_output)
    }

    fn run_confined(
        &self,
        req: &RunRequest,
        scope: crate::WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _change = self.begin_process(scope);
        self.base.run_confined(req, scope, on_output)
    }

    fn run_bounded_confined(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: crate::WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        let _change = self.begin_process(scope);
        self.base.run_bounded_confined(req, limit, scope)
    }

    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run_with_timeout_signal(req, timeout, on_output)
    }

    fn write_from(
        &self,
        p: &Path,
        mode: WriteMode,
        input: &mut dyn std::io::Read,
        len: u64,
    ) -> HostResult<()> {
        self.write_with(p, mode, || self.base.write_from(p, mode, input, len))
    }

    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut crate::DeadlineUpdate<'_>,
    ) -> HostResult<crate::ControlledOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run_controlled(req, graceful, hard_limit, update)
    }

    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run_bounded(req, limit)
    }

    fn run_windows_raw_bounded(
        &self,
        req: &RunRequest,
        raw_args: &[u8],
        limit: usize,
    ) -> HostResult<RunOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run_windows_raw_bounded(req, raw_args, limit)
    }

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _change = self.begin_change(Effect::Global);
        self.base.run_bounded_streaming(req, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _change = self.begin_process(scope);
        self.base
            .run_bounded_confined_streaming(req, limit, scope, on_output)
    }

    crate::forward_host!(
        base,
        env,
        services,
        read,
        read_with_origin,
        read_chunks,
        read_link,
        open_read,
        scratch_file,
        scratch_file_in,
        supports_process_execution,
        open_jobserver,
    );
}

#[cfg(test)]
mod tests {
    use super::store::{MAX_CACHE_BYTES, MAX_CACHE_ENTRIES};
    use super::*;
    use crate::{CommandSpec, Input, Output, PureHost, ReadRange, TimeoutSignal};
    use wefti_base::BString;

    use crate::HostError;
    use std::sync::Mutex;

    type Observer = Arc<dyn Fn() -> HostResult<()> + Send + Sync>;

    #[derive(Default)]
    struct ProbeHost {
        base: PureHost,
        metadata_error: Mutex<Option<ErrorKind>>,
        observer: Mutex<Option<Observer>>,
        listing_gate: Mutex<Option<Arc<Gate>>>,
        /// Pause the first metadata query of this path.
        metadata_gate: Mutex<Option<(PathBuf, Arc<Gate>)>>,
        /// The streaming process methods that the adapter called.
        streamed: Mutex<Vec<&'static str>>,
        atomic_replace_writes: bool,
        zero_ino: bool,
        reject_create_dir_all: bool,
    }

    /// Pause a directory listing until the test releases it.
    #[derive(Default)]
    struct Gate {
        /// Whether a listing entered the gate, and whether the test released it.
        state: Mutex<(bool, bool)>,
        changed: std::sync::Condvar,
    }

    impl Gate {
        fn pass(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            self.changed.notify_all();
            while !state.1 {
                state = self.changed.wait(state).unwrap();
            }
        }

        #[cfg(unix)]
        fn wait_until_entered(&self) {
            let mut state = self.state.lock().unwrap();
            while !state.0 {
                state = self.changed.wait(state).unwrap();
            }
        }

        #[cfg(unix)]
        fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }
    }

    fn fixture_error() -> HostError {
        HostError::unsupported("Cannot access the test host")
    }

    fn map_mount(path: &Path) -> PathBuf {
        path.strip_prefix("/mount")
            .map_or_else(|_| path.to_path_buf(), |rest| Path::new("/work").join(rest))
    }

    impl Host for ProbeHost {
        fn supports_process_execution(&self) -> bool {
            self.base.supports_process_execution()
        }

        fn run(
            &self,
            req: &RunRequest,
            on_output: &mut dyn FnMut(Stream, &[u8]),
        ) -> HostResult<RunOutput> {
            self.base.run(req, on_output)
        }

        fn run_bounded_streaming(
            &self,
            req: &RunRequest,
            limit: usize,
            on_output: &mut dyn FnMut(Stream, &[u8]),
        ) -> HostResult<RunOutput> {
            self.streamed
                .lock()
                .map_err(|_| fixture_error())?
                .push("streaming");
            let output = self.base.run(req, on_output)?;
            crate::check_limit(output, limit)
        }

        fn run_bounded_confined_streaming(
            &self,
            req: &RunRequest,
            limit: usize,
            _scope: WriteScope<'_>,
            on_output: &mut dyn FnMut(Stream, &[u8]),
        ) -> HostResult<RunOutput> {
            self.streamed
                .lock()
                .map_err(|_| fixture_error())?
                .push("confined streaming");
            let output = self.base.run(req, on_output)?;
            crate::check_limit(output, limit)
        }

        fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
            let gate = {
                let mut held = self.metadata_gate.lock().map_err(|_| fixture_error())?;
                match held.as_ref() {
                    Some((path, _)) if path == p => held.take().map(|(_, gate)| gate),
                    _ => None,
                }
            };
            if let Some(gate) = gate {
                gate.pass();
            }
            if let Some(kind) = self
                .metadata_error
                .lock()
                .map_err(|_| fixture_error())?
                .take()
            {
                return Err(HostError::from_io(kind.into(), Some(p.to_path_buf())));
            }
            let mut meta = self.base.metadata(&map_mount(p), follow)?;
            if self.zero_ino {
                meta.ino = 0;
            }
            Ok(meta)
        }

        fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>> {
            self.base.read(p, range)
        }

        fn read_chunks(&self, p: &Path, consume: &mut dyn FnMut(&[u8])) -> HostResult<()> {
            self.base.read_chunks(p, consume)
        }

        fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()> {
            let target = map_mount(p);
            if self.atomic_replace_writes {
                let mut payload = if mode == WriteMode::Append
                    && let Ok(existing) = self
                        .base
                        .read(&target, ReadRange::All { limit: 1024 * 1024 })
                {
                    existing
                } else {
                    Vec::new()
                };
                payload.extend_from_slice(data);
                let staging = target.with_extension("atomic-tmp");
                self.base.write(&staging, &payload, WriteMode::Truncate)?;
                self.base.rename(&staging, &target)?;
            } else {
                self.base.write(&target, data, mode)?;
            }
            let observer = self.observer.lock().map_err(|_| fixture_error())?.clone();
            if let Some(observer) = observer {
                observer()?;
            }
            Ok(())
        }

        fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
            let gate = self
                .listing_gate
                .lock()
                .map_err(|_| fixture_error())?
                .clone();
            if let Some(gate) = gate {
                gate.pass();
            }
            if p == Path::new("/large") {
                return Ok(vec![DirEntry {
                    name: vec![b'x'; MAX_CACHE_BYTES].into(),
                    kind: FileKind::File,
                }]);
            }
            self.base.read_dir(&map_mount(p))
        }

        fn create_dir_all(&self, p: &Path) -> HostResult<()> {
            if self.reject_create_dir_all {
                return Err(HostError::from_io(
                    ErrorKind::PermissionDenied.into(),
                    Some(p.to_path_buf()),
                ));
            }
            self.base.create_dir_all(p)
        }

        fn remove_file(&self, p: &Path) -> HostResult<()> {
            self.base.remove_file(p)
        }

        fn remove_dir(&self, p: &Path) -> HostResult<()> {
            self.base.remove_dir(p)
        }

        fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
            self.base.remove_dir_all(p)
        }

        fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
            self.base.rename(from, to)
        }

        fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
            self.base.rename_noreplace(from, to)
        }

        fn lock_file(
            &self,
            path: &Path,
            timeout: Option<Duration>,
        ) -> HostResult<Box<dyn FileLockGuard>> {
            self.base.lock_file(path, timeout)
        }

        fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()> {
            self.base.copy_file(from, to, opts)
        }

        fn symlink(&self, target: &Path, link: &Path) -> HostResult<()> {
            self.base.symlink(target, link)
        }

        fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()> {
            self.base.hard_link(src, dst)
        }

        fn read_link(&self, p: &Path) -> HostResult<PathBuf> {
            self.base.read_link(p)
        }

        fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
            let canonical = self.base.canonicalize(&map_mount(p))?;
            if p.starts_with("/mount")
                && let Ok(rest) = canonical.strip_prefix("/work")
            {
                return Ok(Path::new("/mount").join(rest));
            }
            Ok(canonical)
        }

        fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()> {
            self.base.set_permissions(p, mode)
        }

        fn set_times(
            &self,
            p: &Path,
            atime: Option<FileTime>,
            mtime: Option<FileTime>,
        ) -> HostResult<()> {
            self.base.set_times(p, atime, mtime)
        }

        fn set_symlink_times(
            &self,
            p: &Path,
            atime: Option<FileTime>,
            mtime: Option<FileTime>,
        ) -> HostResult<()> {
            self.base.set_symlink_times(p, atime, mtime)
        }

        fn env_get(&self, key: &[u8]) -> Option<BString> {
            self.base.env_get(key)
        }

        fn env_set(&self, key: &[u8], value: Option<&[u8]>) {
            self.base.env_set(key, value);
        }

        fn env_all(&self) -> Vec<(BString, BString)> {
            self.base.env_all()
        }

        crate::forward_host!(base, services);
    }

    #[test]
    fn invalidates_metadata_and_listings_across_mount_aliases() -> HostResult<()> {
        let base = ProbeHost::default();
        base.base.seed_file(Path::new("/work/file"), b"a")?;
        let host = MemoHost::new(base);
        let alias = Path::new("/mount/file");
        let root = Path::new("/mount");
        assert_eq!(host.canonicalize(alias)?, alias);
        let stat = host.metadata(alias, Follow::No)?;
        assert_eq!((stat.len, stat.nlink), (1, 1));
        assert_eq!(host.read_dir(root)?.len(), 1);

        host.write(Path::new("/work/file"), b"changed", WriteMode::Truncate)?;
        assert_eq!(host.metadata(alias, Follow::No)?.len, 7);
        host.write(Path::new("/work/other"), b"new", WriteMode::CreateNew)?;
        assert_eq!(host.read_dir(root)?.len(), 2);
        Ok(())
    }

    #[test]
    fn bounded_listing_bypasses_cached_listing_and_respects_limit() -> HostResult<()> {
        let base = Arc::new(ProbeHost::default());
        base.base.seed_file(Path::new("/work/a"), b"a")?;
        let host = MemoHost::from_shared(Arc::clone(&base));
        let root = Path::new("/work");
        assert_eq!(host.read_dir(root)?.len(), 1);
        // An external change that the memo layer does not see.
        base.base.seed_file(Path::new("/work/b"), b"b")?;
        base.base.seed_file(Path::new("/work/c"), b"c")?;
        assert_eq!(host.read_dir(root)?.len(), 1);
        let (entries, truncated) = host.read_dir_bounded(root, 8)?;
        assert_eq!((entries.len(), truncated), (3, false));
        let (entries, truncated) = host.read_dir_bounded(root, 2)?;
        assert_eq!((entries.len(), truncated), (2, true));
        Ok(())
    }

    #[test]
    fn path_on_disk_uses_the_spelling_of_the_base_host() -> HostResult<()> {
        let base = Arc::new(PureHost::default());
        base.seed_file(Path::new("/Tools/Include/Config.h"), b"")?;
        let host = MemoHost::from_shared(base);
        assert_eq!(
            host.path_on_disk(Path::new("/tools/include/config.h")),
            PathBuf::from("/Tools/Include/Config.h")
        );
        Ok(())
    }

    #[test]
    fn transient_errors_do_not_enter_the_cache() -> HostResult<()> {
        let base = Arc::new(ProbeHost::default());
        base.base.seed_file(Path::new("/work/first"), b"data")?;
        base.base.seed_file(Path::new("/work/second"), b"data")?;
        let host = MemoHost::from_shared(Arc::clone(&base));
        for (name, kind, follow) in [
            ("/work/first", ErrorKind::Interrupted, Follow::Yes),
            ("/work/second", ErrorKind::PermissionDenied, Follow::No),
        ] {
            let p = Path::new(name);
            *base.metadata_error.lock().map_err(|_| fixture_error())? = Some(kind);
            assert!(matches!(host.metadata(p, follow), Err(err) if err.kind == kind));
            assert_eq!(host.metadata(p, follow)?.len, 4);
        }
        assert_eq!(host.stats().hits, 0);
        Ok(())
    }

    #[test]
    fn limits_entries_and_bypasses_large_listings() -> HostResult<()> {
        let host = MemoHost::new(ProbeHost::default());
        for _ in 0..2 {
            assert_eq!(host.read_dir(Path::new("/large"))?.len(), 1);
        }
        assert_eq!(host.read_cache().store.entries(), 0);
        assert_eq!(host.stats().misses, 2);
        for id in 0..=MAX_CACHE_ENTRIES {
            let p = Path::new("/work").join(format!("é{id}"));
            assert!(host.metadata(&p, Follow::No).is_err());
        }
        let (entries, bytes) = recount(&host);
        assert!(entries > 0 && entries <= MAX_CACHE_ENTRIES);
        assert!(bytes <= MAX_CACHE_BYTES);
        Ok(())
    }

    #[test]
    fn mutation_can_query_the_adapter_before_it_returns() -> HostResult<()> {
        let base = Arc::new(ProbeHost::default());
        let host = Arc::new(MemoHost::from_shared(Arc::clone(&base)));
        let p = Path::new("/work/file");
        assert!(host.metadata(p, Follow::No).is_err());
        let weak = Arc::downgrade(&host);
        *base.observer.lock().map_err(|_| fixture_error())? = Some(Arc::new(move || {
            let host = weak.upgrade().ok_or_else(fixture_error)?;
            assert!(host.cache.try_read().is_ok());
            assert_eq!(host.metadata(p, Follow::No)?.len, 3);
            assert_eq!(host.read_cache().store.entries(), 0);
            Ok(())
        }));
        host.write(p, b"new", WriteMode::CreateNew)?;
        assert_eq!(host.metadata(p, Follow::No)?.len, 3);
        assert_eq!(host.read_cache().store.entries(), 1);
        Ok(())
    }

    #[test]
    fn caches_successes_failures_and_follow_modes() -> HostResult<()> {
        let base = PureHost::default();
        let link = Path::new("/work/link");
        let target = Path::new("/work/file");
        let missing = Path::new("/work/missing");
        base.seed_file(target, b"file")?;
        base.symlink(target, link)?;
        let host = MemoHost::new(base);
        for _ in 0..2 {
            assert_eq!(host.metadata(link, Follow::No)?.kind, FileKind::Symlink);
            assert_eq!(host.metadata(link, Follow::Yes)?.kind, FileKind::File);
            assert!(
                matches!(host.metadata(missing, Follow::Yes), Err(err) if err.kind == ErrorKind::NotFound)
            );
            assert_eq!(host.read_dir(Path::new("/work"))?.len(), 2);
            assert_eq!(host.canonicalize(link)?, target);
        }
        assert_eq!(
            host.stats(),
            MemoStats {
                hits: 5,
                misses: 5,
                invalidations: 0
            }
        );
        Ok(())
    }

    #[test]
    fn refreshes_cached_link_times_after_a_forwarded_update() -> HostResult<()> {
        let base = PureHost::default();
        let link = Path::new("/work/link");
        base.symlink(Path::new("missing"), link)?;
        let host = MemoHost::new(crate::NoProcessHost::new(base));
        let before = host.metadata(link, Follow::No)?;

        let mtime = FileTime { secs: 11, nanos: 5 };
        host.set_symlink_times(link, None, Some(mtime))?;
        let updated = host.metadata(link, Follow::No)?;
        assert_eq!(updated.mtime, mtime);
        assert_eq!(updated.atime, before.atime);
        Ok(())
    }

    #[test]
    fn invalidates_paths_parents_subtrees_and_aliases() -> HostResult<()> {
        let base = PureHost::default();
        let work = Path::new("/work");
        let path = work.join("dir/item");
        let sibling = work.join("sibling");
        base.seed_file(&sibling, b"same")?;
        let host = MemoHost::new(base);

        assert_eq!(host.read_dir(work)?.len(), 1);
        assert!(host.metadata(&path, Follow::Yes).is_err());
        host.metadata(&sibling, Follow::Yes)?;
        host.create_dir_all(&work.join("dir"))?;
        host.write(&path, b"new", WriteMode::Truncate)?;
        assert_eq!(host.read_dir(work)?.len(), 2);
        // Changes to other names leave the sibling answer in the cache.
        let before = host.stats();
        assert_eq!(host.metadata(&sibling, Follow::Yes)?.len, 4);
        assert_eq!(host.stats().hits, before.hits + 1);

        let link = work.join("link");
        let hard = work.join("hard");
        host.symlink(&path, &link)?;
        host.hard_link(&path, &hard)?;
        assert_eq!(host.metadata(&path, Follow::Yes)?.len, 3);
        assert_eq!(host.metadata(&link, Follow::Yes)?.len, 3);
        let before = host.stats();
        host.write(&hard, b"er", WriteMode::Append)?;
        assert_eq!(host.metadata(&path, Follow::Yes)?.len, 5);
        assert_eq!(host.metadata(&link, Follow::Yes)?.len, 5);
        assert_eq!(host.stats().invalidations, before.invalidations + 1);

        let renamed = work.join("moved");
        host.rename_noreplace(&work.join("dir"), &renamed)?;
        assert!(host.metadata(&path, Follow::Yes).is_err());
        assert!(host.canonicalize(&link).is_err());
        assert_eq!(host.metadata(&renamed.join("item"), Follow::No)?.len, 5);
        host.remove_dir_all(&renamed)?;
        assert!(host.metadata(&renamed.join("item"), Follow::No).is_err());
        Ok(())
    }

    #[test]
    fn process_methods_clear_the_cache_and_allow_reentrant_queries() -> HostResult<()> {
        let base = PureHost::default();
        let file = Path::new("/work/file");
        base.seed_file(file, b"")?;
        base.set_command_handler(move |base, _, output| {
            base.write(file, b"a", WriteMode::Append)?;
            output(Stream::Stdout, b"update");
            base.write(file, b"b", WriteMode::Append)?;
            Ok(RunOutput::default())
        })?;
        let host = MemoHost::new(base);
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "mock".into(),
                args: Vec::new(),
            }],
            cwd: PathBuf::from("/work"),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: true,
            default_error_mode: false,
        };
        assert_eq!(host.metadata(file, Follow::Yes)?.len, 0);
        let mut during_run = None;
        host.run(&request, &mut |_, _| {
            during_run = host.metadata(file, Follow::Yes).ok().map(|stat| stat.len);
        })?;
        assert_eq!(during_run, Some(1));
        assert_eq!(host.metadata(file, Follow::Yes)?.len, 2);
        let graceful = GracefulTimeout {
            signal: TimeoutSignal::Terminate,
            grace: Duration::ZERO,
        };
        host.run_with_timeout_signal(&request, graceful, &mut |_, _| {})?;
        assert_eq!(host.metadata(file, Follow::Yes)?.len, 4);
        host.run_bounded(&request, 128)?;
        assert_eq!(host.metadata(file, Follow::Yes)?.len, 6);
        assert_eq!(host.stats().invalidations, 3);
        Ok(())
    }
    #[test]
    #[cfg(unix)]
    fn child_process_preserves_protected_sdk_generation() -> HostResult<()> {
        struct ReliableHost {
            base: PureHost,
            writable: std::sync::atomic::AtomicBool,
        }

        impl Host for ReliableHost {
            crate::forward_host!(base, fs, env, process, services);

            fn directory_times_track_names(&self) -> bool {
                true
            }

            fn write_access_denied(&self, _path: &Path) -> bool {
                !self.writable.load(Ordering::Relaxed)
            }
        }

        let base = PureHost::default();
        let sdk = Path::new("/sdk");
        let writable = Path::new("/work");
        base.create_dir_all(sdk)?;
        base.set_effective_uid(Some(501))?;
        base.set_owner(writable, Some(501))?;
        let memo = MemoHost::new(ReliableHost {
            base,
            writable: std::sync::atomic::AtomicBool::new(false),
        });
        let protected = memo.stable_sdk_generation_for(sdk);
        assert!(protected.is_some());
        assert!(memo.stable_sdk_generation_for(writable).is_none());
        memo.base.writable.store(true, Ordering::Relaxed);
        assert!(memo.stable_sdk_generation_for(sdk).is_none());
        memo.base.writable.store(false, Ordering::Relaxed);
        let work = memo.stable_generation_for(writable);
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "mock".into(),
                args: Vec::new(),
            }],
            cwd: writable.to_owned(),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(1)),
            tee: false,
            default_error_mode: false,
        };
        memo.base
            .base
            .set_command_handler(|_, _, _| Ok(RunOutput::default()))?;
        memo.run_bounded(&request, 128)?;
        assert_eq!(memo.stable_sdk_generation_for(sdk), protected);
        assert_ne!(memo.stable_generation_for(writable), work);
        memo.clear();
        assert_ne!(memo.stable_sdk_generation_for(sdk), protected);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn directory_negatives_match_native_enoent_and_expire_on_create() -> HostResult<()> {
        let base = Arc::new(crate::NativeHost::new()?);
        let temp = tempfile::tempdir().map_err(|error| HostError::from_io(error, None))?;
        let root = base.canonicalize(temp.path())?;
        let present = root.join("KIND");
        base.write(&present, b"exists", WriteMode::CreateNew)?;
        let memo = MemoHost::from_shared(base.clone());
        for n in 0..LIST_AFTER_MISSES {
            let path = root.join(format!("missing{n}"));
            assert_eq!(
                memo.metadata(&path, Follow::No),
                base.metadata(&path, Follow::No)
            );
        }
        let missing = root.join("libsample");
        let before = memo.stats();
        assert_eq!(
            memo.metadata(&missing, Follow::Yes),
            base.metadata(&missing, Follow::Yes)
        );
        assert_eq!(
            memo.metadata(&missing, Follow::No),
            base.metadata(&missing, Follow::No)
        );
        assert_eq!(memo.canonicalize(&missing), base.canonicalize(&missing));
        assert_eq!(memo.stats().hits, before.hits + 3);
        assert_eq!(
            memo.metadata(&root.join("kind"), Follow::Yes),
            base.metadata(&root.join("kind"), Follow::Yes)
        );
        assert_eq!(memo.metadata(&present, Follow::No)?.len, 6);
        memo.write(&missing, b"found", WriteMode::CreateNew)?;
        assert_eq!(memo.metadata(&missing, Follow::Yes)?.len, 5);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn directory_listing_runs_without_the_lock_and_cannot_publish_stale_facts() -> HostResult<()> {
        use std::sync::mpsc;
        let dir = Path::new("/work/dir");
        let base = Arc::new(ProbeHost::default());
        base.base.seed_file(&dir.join("present"), b"x")?;
        let gate = Arc::new(Gate::default());
        *base.listing_gate.lock().map_err(|_| fixture_error())? = Some(Arc::clone(&gate));
        let memo = Arc::new(MemoHost::from_shared(base));

        // The eighth miss in the directory starts a listing, which the gate pauses.
        let lister = {
            let memo = Arc::clone(&memo);
            std::thread::spawn(move || {
                for n in 0..LIST_AFTER_MISSES {
                    let _ = memo.metadata(&dir.join(format!("missing{n}")), Follow::No);
                }
            })
        };
        gate.wait_until_entered();

        // Another reader proceeds while the listing is paused.
        let (sent, received) = mpsc::channel();
        let reader = {
            let memo = Arc::clone(&memo);
            std::thread::spawn(move || {
                let _ = sent.send(memo.metadata(&dir.join("present"), Follow::No).is_ok());
            })
        };
        assert_eq!(received.recv_timeout(Duration::from_secs(5)), Ok(true));
        reader.join().unwrap();

        // A file created during the listing must not be hidden by the stale listing.
        memo.write(&dir.join("late"), b"y", WriteMode::CreateNew)?;
        gate.release();
        lister.join().unwrap();
        assert!(memo.metadata(&dir.join("late"), Follow::No).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_clear_during_a_change_drops_the_state_that_the_change_holds() -> HostResult<()> {
        let base = Arc::new(ProbeHost::default());
        base.base.seed_file(Path::new("/work/a"), b"a")?;
        let memo = Arc::new(MemoHost::from_shared(Arc::clone(&base)));
        memo.metadata(Path::new("/work/a"), Follow::No)?;
        assert_eq!(memo.read_cache().store.entries(), 1);
        let gate = Arc::new(Gate::default());
        *base.metadata_gate.lock().map_err(|_| fixture_error())? =
            Some((PathBuf::from("/work/b"), Arc::clone(&gate)));
        // The change holds the cached state while it resolves its path.
        let writer = {
            let memo = Arc::clone(&memo);
            std::thread::spawn(move || memo.write(Path::new("/work/b"), b"b", WriteMode::CreateNew))
        };
        gate.wait_until_entered();
        // Another handle changes a cached path, and the caller reports it.
        base.base
            .write(Path::new("/work/a"), b"changed", WriteMode::Truncate)?;
        memo.clear();
        gate.release();
        writer.join().map_err(|_| fixture_error())??;
        assert_eq!(memo.read_cache().store.entries(), 0);
        assert_eq!(memo.metadata(Path::new("/work/a"), Follow::No)?.len, 7);
        Ok(())
    }

    #[test]
    fn streaming_processes_invalidate_and_keep_the_output_limit_of_the_base() -> HostResult<()> {
        let base = Arc::new(ProbeHost::default());
        let inside = Path::new("/work/out/file");
        let outside = Path::new("/work/src/file");
        base.base.seed_file(inside, b"")?;
        base.base.seed_file(outside, b"")?;
        base.base.set_command_handler(move |base, _, output| {
            base.write(inside, b"x", WriteMode::Append)?;
            output(Stream::Stdout, b"streamed");
            Ok(RunOutput {
                results: vec![crate::ProcessResult::Exited(0)],
                stdout: b"captured".to_vec(),
                ..RunOutput::default()
            })
        })?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "mock".into(),
                args: Vec::new(),
            }],
            cwd: PathBuf::from("/work"),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: true,
            default_error_mode: false,
        };
        assert_eq!(memo.metadata(inside, Follow::No)?.len, 0);
        let mut chunks = Vec::new();
        let output =
            memo.run_bounded_streaming(&request, 64, &mut |_, bytes| chunks.push(bytes.to_vec()))?;
        assert_eq!(output.stdout, b"captured");
        assert_eq!(chunks, [b"streamed".to_vec()]);
        assert_eq!(memo.metadata(inside, Follow::No)?.len, 1);
        // The base enforces the limit.
        assert!(
            memo.run_bounded_streaming(&request, 4, &mut |_, _| {})
                .is_err()
        );
        assert_eq!(memo.metadata(inside, Follow::No)?.len, 2);

        // A confined process ends only the answers below its scope.
        memo.metadata(outside, Follow::No)?;
        let scope = [Path::new("/work/out")];
        let before = memo.stats();
        memo.run_bounded_confined_streaming(&request, 64, WriteScope(&scope), &mut |_, _| {})?;
        assert_eq!(memo.metadata(outside, Follow::No)?.len, 0);
        assert_eq!(memo.stats().hits, before.hits + 1);
        assert_eq!(memo.metadata(inside, Follow::No)?.len, 3);
        assert_eq!(
            *base.streamed.lock().map_err(|_| fixture_error())?,
            ["streaming", "streaming", "confined streaming"]
        );
        Ok(())
    }

    /// Compare every cached answer for `paths` with a fresh base query.
    #[cfg(unix)]
    fn assert_matches_base<H: Host>(memo: &MemoHost<H>, base: &H, paths: &[PathBuf]) {
        // Reads can change the access time, so compare everything else.
        fn stat(result: HostResult<Metadata>) -> Result<Metadata, ErrorKind> {
            result
                .map(|metadata| Metadata {
                    atime: FileTime::default(),
                    ..metadata
                })
                .map_err(|error| error.kind)
        }
        fn listing(
            result: HostResult<Vec<DirEntry>>,
        ) -> Result<Vec<(BString, FileKind)>, ErrorKind> {
            result
                .map(|entries| {
                    let mut names: Vec<_> = entries.into_iter().map(|e| (e.name, e.kind)).collect();
                    names.sort_by(|left, right| left.0.cmp(&right.0));
                    names
                })
                .map_err(|error| error.kind)
        }
        for path in paths {
            for follow in [Follow::Yes, Follow::No] {
                assert_eq!(
                    stat(memo.metadata(path, follow)),
                    stat(base.metadata(path, follow)),
                    "{} {follow:?}",
                    path.display()
                );
            }
            assert_eq!(
                listing(memo.read_dir(path)),
                listing(base.read_dir(path)),
                "{}",
                path.display()
            );
            assert_eq!(
                memo.canonicalize(path).map_err(|error| error.kind),
                base.canonicalize(path).map_err(|error| error.kind),
                "{}",
                path.display()
            );
        }
    }

    /// Return the cache charges recounted from the retained records.
    fn recount<H: Host + ?Sized>(memo: &MemoHost<H>) -> (usize, usize) {
        let cache = memo.read_cache();
        let charges = cache.store.recount();
        assert_eq!(charges.1, cache.store.bytes());
        charges
    }

    /// Return `true` if the cache would answer a metadata query for `path`.
    fn serves_stat<H: Host + ?Sized>(memo: &MemoHost<H>, path: &Path) -> bool {
        let cache = memo.read_cache();
        [Follow::Yes, Follow::No].into_iter().any(|follow| {
            matches!(
                cache.store.peek_stat(path, follow, cache.epoch),
                Peek::Hit(_)
            )
        })
    }

    #[cfg(unix)]
    fn native_fixture() -> HostResult<(tempfile::TempDir, Arc<crate::NativeHost>, PathBuf)> {
        let temp = tempfile::tempdir().map_err(|error| HostError::from_io(error, None))?;
        let base = Arc::new(crate::NativeHost::new()?);
        let root = base.canonicalize(temp.path())?;
        Ok((temp, base, root))
    }

    #[test]
    #[cfg(unix)]
    fn writes_through_a_directory_link_alias_invalidate_the_other_spelling() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let real = root.join("private/tmp");
        base.create_dir_all(&real)?;
        base.write(&real.join("file"), b"a", WriteMode::CreateNew)?;
        // `tmp` points to `private/tmp`, as `/tmp` does on macOS.
        let alias = root.join("tmp");
        base.symlink(Path::new("private/tmp"), &alias)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        let paths = [
            alias.join("file"),
            real.join("file"),
            alias.clone(),
            real.clone(),
            alias.join("new"),
            real.join("new"),
        ];
        assert_matches_base(&memo, &base, &paths);
        memo.write(&alias.join("file"), b"longer", WriteMode::Truncate)?;
        assert_matches_base(&memo, &base, &paths);
        memo.write(&real.join("new"), b"n", WriteMode::CreateNew)?;
        assert_matches_base(&memo, &base, &paths);
        memo.remove_file(&alias.join("new"))?;
        assert_matches_base(&memo, &base, &paths);
        recount(&memo);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn writes_through_tmp_invalidate_private_tmp() -> HostResult<()> {
        let base = Arc::new(crate::NativeHost::new()?);
        let temp = tempfile::Builder::new()
            .tempdir_in("/tmp")
            .map_err(|error| HostError::from_io(error, None))?;
        let name = temp.path().file_name().ok_or_else(fixture_error)?;
        let tmp = Path::new("/tmp").join(name);
        let private = Path::new("/private/tmp").join(name);
        base.write(&tmp.join("file"), b"a", WriteMode::CreateNew)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        let paths = [
            tmp.join("file"),
            private.join("file"),
            tmp.clone(),
            private.clone(),
        ];
        assert_matches_base(&memo, &base, &paths);
        memo.write(&tmp.join("file"), b"changed", WriteMode::Truncate)?;
        assert_matches_base(&memo, &base, &paths);
        memo.write(&private.join("other"), b"o", WriteMode::CreateNew)?;
        assert_matches_base(&memo, &base, &paths);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn hard_link_changes_invalidate_every_name_of_the_object() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let (one, two) = (root.join("one"), root.join("two"));
        base.create_dir_all(&one)?;
        base.create_dir_all(&two)?;
        let a = one.join("a");
        let b = two.join("b");
        let c = two.join("c");
        base.write(&a, b"data", WriteMode::CreateNew)?;
        base.hard_link(&a, &b)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        let paths = [a.clone(), b.clone(), c.clone()];
        assert_matches_base(&memo, &base, &paths);
        memo.write(&a, b"longer data", WriteMode::Truncate)?;
        assert_matches_base(&memo, &base, &paths);
        memo.set_permissions(&a, 0o600)?;
        assert_matches_base(&memo, &base, &paths);
        // A new link and an unlink change the link count of the other names.
        memo.hard_link(&a, &c)?;
        assert_matches_base(&memo, &base, &paths);
        memo.remove_file(&b)?;
        assert_matches_base(&memo, &base, &paths);
        recount(&memo);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn renames_and_link_targets_invalidate_dependent_resolutions() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let (from, to, other) = (root.join("from"), root.join("to"), root.join("other"));
        base.create_dir_all(&from.join("sub"))?;
        base.create_dir_all(&to.join("old"))?;
        base.create_dir_all(&other)?;
        base.write(&from.join("sub/file"), b"from", WriteMode::CreateNew)?;
        base.write(&to.join("old/file"), b"to", WriteMode::CreateNew)?;
        // A link elsewhere points into the renamed subtree.
        let link = other.join("link");
        base.symlink(&from.join("sub"), &link)?;
        // A dangling link becomes valid when its target appears.
        let dangling = other.join("dangling");
        base.symlink(&root.join("later/file"), &dangling)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        let paths = [
            from.clone(),
            from.join("sub"),
            from.join("sub/file"),
            to.clone(),
            to.join("sub/file"),
            to.join("old/file"),
            link.clone(),
            link.join("file"),
            dangling.clone(),
            root.join("later"),
            root.join("later/file"),
            other.clone(),
        ];
        assert_matches_base(&memo, &base, &paths);
        memo.remove_dir_all(&to)?;
        assert_matches_base(&memo, &base, &paths);
        memo.rename(&from, &to)?;
        assert_matches_base(&memo, &base, &paths);
        memo.create_dir_all(&root.join("later"))?;
        assert_matches_base(&memo, &base, &paths);
        memo.write(&root.join("later/file"), b"later", WriteMode::CreateNew)?;
        assert_matches_base(&memo, &base, &paths);
        // Replace the link with a link to a different target.
        memo.remove_file(&link)?;
        memo.symlink(&to.join("sub"), &link)?;
        assert_matches_base(&memo, &base, &paths);
        recount(&memo);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn names_created_through_an_alias_expire_negative_facts() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let real = root.join("real");
        base.create_dir_all(&real)?;
        let alias = root.join("alias");
        base.symlink(&real, &alias)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        for n in 0..LIST_AFTER_MISSES {
            assert!(
                memo.metadata(&real.join(format!("missing{n}")), Follow::No)
                    .is_err()
            );
        }
        assert!(memo.read_cache().store.holds_listing(&real));
        let created = real.join("created");
        assert!(memo.metadata(&created, Follow::No).is_err());
        memo.write(&alias.join("created"), b"c", WriteMode::CreateNew)?;
        assert_eq!(memo.metadata(&created, Follow::No)?.len, 1);
        assert_matches_base(&memo, &base, &[real.clone(), created]);
        recount(&memo);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn scoped_writes_keep_unrelated_answers_and_exact_charges() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let (tools, scratch) = (root.join("tools"), root.join("scratch"));
        base.create_dir_all(&tools)?;
        base.create_dir_all(&scratch)?;
        let tool = tools.join("cc");
        base.write(&tool, b"tool", WriteMode::CreateNew)?;
        let memo = MemoHost::from_shared(Arc::clone(&base));
        for round in 0..4 {
            memo.metadata(&tool, Follow::Yes)?;
            memo.canonicalize(&tool)?;
            memo.read_dir(&tools)?;
            let file = scratch.join(format!("probe{round}"));
            assert!(memo.metadata(&file, Follow::No).is_err());
            let before = memo.stats();
            memo.write(&file, b"x", WriteMode::CreateNew)?;
            // The write leaves the tool answers in the cache.
            memo.metadata(&tool, Follow::Yes)?;
            memo.canonicalize(&tool)?;
            memo.read_dir(&tools)?;
            assert_eq!(memo.stats().hits, before.hits + 3);
            assert_eq!(memo.metadata(&file, Follow::No)?.len, 1);
            recount(&memo);
        }
        // A process call still ends every metadata answer.
        drop(memo.begin_change(Effect::Global));
        assert!(!serves_stat(&memo, &tool));
        recount(&memo);
        Ok(())
    }

    #[test]
    fn queries_bypass_retained_answers_while_a_change_is_active() -> HostResult<()> {
        let base = PureHost::default();
        let kept = Path::new("/work/kept");
        base.seed_file(kept, b"kept")?;
        base.seed_file(Path::new("/scratch/file"), b"s")?;
        let memo = MemoHost::new(base);
        memo.metadata(kept, Follow::Yes)?;
        let first = memo.begin_change_for(&[Path::new("/scratch/file")]);
        let second = memo.begin_change_for(&[Path::new("/scratch/other")]);
        let before = memo.stats();
        memo.metadata(kept, Follow::Yes)?;
        assert_eq!(memo.stats().hits, before.hits);
        drop(first);
        memo.metadata(kept, Follow::Yes)?;
        assert_eq!(memo.stats().hits, before.hits);
        drop(second);
        // The changes overlapped, so the answer left the cache.
        assert_eq!(memo.metadata(kept, Follow::Yes)?.len, 4);
        assert_eq!(memo.stats().hits, before.hits);
        memo.metadata(kept, Follow::Yes)?;
        assert_eq!(memo.stats().hits, before.hits + 1);
        Ok(())
    }

    #[test]
    fn deep_writes_through_a_mount_alias_change_tracked_generations() -> HostResult<()> {
        let base = ProbeHost::default();
        base.base
            .seed_file(Path::new("/work/sub/deep/old.h"), b"o")?;
        let host = MemoHost::new(base);
        let before = host.stable_generation_for(Path::new("/work"));
        let other = host.stable_generation_for(Path::new("/other"));
        // `/mount` reaches the same objects as `/work`, without a link.
        host.write(
            Path::new("/mount/sub/deep/new.h"),
            b"n",
            WriteMode::CreateNew,
        )?;
        assert_ne!(host.stable_generation_for(Path::new("/work")), before);
        assert_eq!(host.stable_generation_for(Path::new("/other")), other);
        Ok(())
    }

    #[test]
    fn overlapping_changes_keep_no_answer() -> HostResult<()> {
        let base = PureHost::default();
        let kept = Path::new("/work/kept");
        base.seed_file(kept, b"kept")?;
        let memo = MemoHost::new(base);
        memo.metadata(kept, Follow::Yes)?;
        let first = memo.begin_change_for(&[Path::new("/scratch/one")]);
        // The first change retains the unrelated answer.
        assert!(serves_stat(&memo, kept));
        let second = memo.begin_change_for(&[Path::new("/scratch/two")]);
        // A change during another change ends every metadata answer.
        assert!(!serves_stat(&memo, kept));
        drop(first);
        drop(second);
        Ok(())
    }

    #[test]
    fn listings_skip_filesystems_with_hidden_names() {
        for path in ["/proc/1", "/dev/fd", "/sys/kernel", "/net/server/share"] {
            assert!(unlisted_filesystem(Path::new(path)), "{path}");
        }
        assert!(!unlisted_filesystem(Path::new("/network/share")));
    }

    #[test]
    #[cfg(windows)]
    fn directory_negatives_are_disabled_on_windows() {
        assert!(negative_leaf(Path::new("C:\\work\\missing")).is_none());
    }

    #[test]
    fn create_dir_all_on_existing_dir_and_dir_symlink_preserves_cache() -> HostResult<()> {
        let base = PureHost::default();
        let dir = Path::new("/work/existing");
        let dir_link = Path::new("/work/dir_link");
        let file = Path::new("/work/file");
        let dangling = Path::new("/work/dangling");
        base.create_dir_all(dir)?;
        base.symlink(dir, dir_link)?;
        base.seed_file(file, b"keep")?;
        base.symlink(Path::new("/work/missing_target"), dangling)?;
        let memo = MemoHost::new(base);

        // Populate cache entries and a tracked generation.
        assert_eq!(memo.metadata(dir, Follow::Yes)?.kind, FileKind::Dir);
        assert_eq!(memo.metadata(file, Follow::Yes)?.len, 4);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 4);
        assert_eq!(memo.canonicalize(dir_link)?, dir);
        let gen_before = memo.stable_generation_for(Path::new("/work"));
        assert!(gen_before.is_some());
        let charges_before = recount(&memo);

        // Existing directory and symlink-to-directory take the zero-invalidation fast path.
        memo.create_dir_all(dir)?;
        memo.create_dir_all(dir_link)?;
        assert_eq!(memo.stats().invalidations, 0);
        assert_eq!(recount(&memo), charges_before);
        assert_eq!(memo.stable_generation_for(Path::new("/work")), gen_before);
        for path in [dir, file] {
            assert!(memo.read_cache().store.holds_unresolved(path));
        }

        let hits_before = memo.stats().hits;
        assert_eq!(memo.metadata(dir, Follow::Yes)?.kind, FileKind::Dir);
        assert_eq!(memo.metadata(file, Follow::Yes)?.len, 4);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 4);
        assert_eq!(memo.canonicalize(dir_link)?, dir);
        assert_eq!(memo.stats().hits, hits_before + 4);

        // Non-directory and dangling symlink still report errors cleanly.
        assert!(memo.create_dir_all(file).is_err());
        assert!(memo.create_dir_all(dangling).is_err());

        // Creating a brand-new directory invalidates parent listings.
        let created = Path::new("/work/created");
        memo.create_dir_all(created)?;
        assert_eq!(memo.metadata(created, Follow::No)?.kind, FileKind::Dir);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 5);
        recount(&memo);
        Ok(())
    }

    #[test]
    fn in_place_write_invalidates_aliases_and_preserves_unrelated_entries() -> HostResult<()> {
        let base = PureHost::default();
        let real_dir = Path::new("/work/real");
        let alias_dir = Path::new("/work/alias_dir");
        let unrelated_dir = Path::new("/work/unrelated");
        let target = real_dir.join("target");
        let alias_target = alias_dir.join("target");
        let hard = Path::new("/work/hard");
        let link = Path::new("/work/link");
        let src = Path::new("/work/src");

        base.seed_file(&target, b"abc")?;
        base.symlink(real_dir, alias_dir)?;
        base.hard_link(&target, hard)?;
        base.symlink(&target, link)?;
        base.seed_file(src, b"copied-payload")?;
        let mut unrelated_files = Vec::new();
        for idx in 0..32 {
            let p = unrelated_dir.join(format!("f{idx}"));
            base.seed_file(&p, b"u")?;
            unrelated_files.push(p);
        }

        let memo = MemoHost::new(base);
        // Prime cache for target, hard link, symlink, symlinked-dir alias, listings, and unrelated files.
        assert_eq!(memo.metadata(&target, Follow::Yes)?.len, 3);
        assert_eq!(memo.metadata(&target, Follow::No)?.len, 3);
        assert_eq!(memo.metadata(&alias_target, Follow::Yes)?.len, 3);
        assert_eq!(memo.metadata(&alias_target, Follow::No)?.len, 3);
        assert_eq!(memo.metadata(hard, Follow::No)?.len, 3);
        assert_eq!(memo.metadata(link, Follow::Yes)?.len, 3);
        assert_eq!(memo.metadata(link, Follow::No)?.kind, FileKind::Symlink);
        assert_eq!(memo.read_dir(real_dir)?.len(), 1);
        assert_eq!(memo.read_dir(unrelated_dir)?.len(), 32);
        for p in &unrelated_files {
            assert_eq!(memo.metadata(p, Follow::No)?.len, 1);
        }
        let work_gen = memo.stable_generation_for(Path::new("/work"));
        let other_gen = memo.stable_generation_for(Path::new("/other"));
        assert!(work_gen.is_some());
        assert!(other_gen.is_some());

        // Append to existing file via direct path: evicts only entries for that inode in O(1).
        memo.write(&target, b"def", WriteMode::Append)?;
        let all = ReadRange::All { limit: 64 };
        for alias in [target.as_path(), alias_target.as_path(), hard, link] {
            assert_eq!(memo.read(alias, all)?, b"abcdef");
            assert_eq!(memo.metadata(alias, Follow::Yes)?.len, 6);
        }
        assert_eq!(memo.metadata(&target, Follow::No)?.len, 6);
        assert_eq!(memo.metadata(&alias_target, Follow::No)?.len, 6);
        assert_eq!(memo.metadata(hard, Follow::No)?.len, 6);

        // Unrelated entries and directory listings survived without scope resolution.
        {
            let cache = memo.read_cache();
            for p in &unrelated_files {
                assert!(cache.store.holds_unresolved(p));
            }
        }
        let hits_before = memo.stats().hits;
        assert_eq!(memo.read_dir(real_dir)?.len(), 1);
        assert_eq!(memo.read_dir(unrelated_dir)?.len(), 32);
        for p in &unrelated_files {
            assert_eq!(memo.metadata(p, Follow::No)?.len, 1);
        }
        assert_eq!(memo.stats().hits, hits_before + 34);

        // Tracked generations advance soundly on in-place file writes while preserving cached entries.
        assert_ne!(memo.stable_generation_for(Path::new("/work")), work_gen);
        assert_ne!(memo.stable_generation_for(Path::new("/other")), other_gen);
        recount(&memo);

        // Streamed append (`write_from`) and `copy_file` onto an existing file also invalidate aliases.
        let mut extra: &[u8] = b"gh";
        memo.write_from(&alias_target, WriteMode::Append, &mut extra, 2)?;
        assert_eq!(memo.metadata(hard, Follow::No)?.len, 8);
        assert_eq!(memo.metadata(link, Follow::Yes)?.len, 8);

        memo.copy_file(src, hard, CopyOptions::default())?;
        assert_eq!(memo.metadata(&target, Follow::Yes)?.len, 14);
        assert_eq!(memo.metadata(&alias_target, Follow::Yes)?.len, 14);
        assert_eq!(memo.metadata(link, Follow::Yes)?.len, 14);
        recount(&memo);
        Ok(())
    }

    #[test]
    fn creating_new_file_invalidates_parent_listing_and_negative_lookups() -> HostResult<()> {
        let base = PureHost::default();
        let dir = Path::new("/work/dir");
        let new_file = dir.join("fresh.inc");
        let dangling = Path::new("/work/dangling_to_fresh");
        let unrelated = Path::new("/work/unrelated");
        base.create_dir_all(dir)?;
        base.symlink(&new_file, dangling)?;
        base.seed_file(unrelated, b"keep")?;

        let memo = MemoHost::new(base);
        assert!(memo.read_dir(dir)?.is_empty());
        assert!(memo.metadata(&new_file, Follow::No).is_err());
        assert!(memo.metadata(dangling, Follow::Yes).is_err());
        assert!(memo.canonicalize(dangling).is_err());
        assert_eq!(memo.metadata(unrelated, Follow::Yes)?.len, 4);

        // First `WriteMode::Append` creates the file (Case B): parent listing and
        // negative lookups (including the dangling symlink) must invalidate.
        memo.write(&new_file, b"line1\n", WriteMode::Append)?;
        assert_eq!(memo.read_dir(dir)?.len(), 1);
        assert_eq!(memo.metadata(&new_file, Follow::No)?.len, 6);
        assert_eq!(memo.metadata(dangling, Follow::Yes)?.len, 6);
        assert_eq!(memo.canonicalize(dangling)?, new_file);
        let hits_before = memo.stats().hits;
        assert_eq!(memo.metadata(unrelated, Follow::Yes)?.len, 4);
        assert_eq!(memo.stats().hits, hits_before + 1);
        recount(&memo);
        Ok(())
    }

    #[test]
    fn atomic_rename_write_and_zero_inode_fall_back_soundly() -> HostResult<()> {
        // Case 1: a host whose `write` replaces the target inode via atomic rename.
        let base = ProbeHost {
            atomic_replace_writes: true,
            ..ProbeHost::default()
        };
        let target = Path::new("/work/replaced");
        let hard = Path::new("/work/hard");
        let unrelated = Path::new("/work/unrelated");
        base.base.seed_file(target, b"old")?;
        base.base.hard_link(target, hard)?;
        base.base.seed_file(unrelated, b"stay")?;

        let memo = MemoHost::new(base);
        let old_meta = memo.metadata(target, Follow::No)?;
        assert_eq!(memo.metadata(hard, Follow::No)?.ino, old_meta.ino);
        assert_eq!(memo.metadata(unrelated, Follow::No)?.len, 4);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 3);
        let other_gen = memo.stable_generation_for(Path::new("/other"));
        assert!(other_gen.is_some());

        memo.write(target, b"replaced-contents", WriteMode::Truncate)?;
        // Inode changed, so the fallback ended all cached answers and advanced tracked roots.
        for path in [target, hard, unrelated] {
            assert!(!serves_stat(&memo, path));
        }
        assert_ne!(memo.stable_generation_for(Path::new("/other")), other_gen);
        let new_meta = memo.metadata(target, Follow::No)?;
        assert_ne!(new_meta.ino, old_meta.ino);
        assert_eq!(new_meta.len, 17);
        assert_eq!(memo.metadata(hard, Follow::No)?.len, 3);
        recount(&memo);

        // Case 2: a host that reports `ino == 0` (unknown file identity) falls back cleanly.
        let zero_base = ProbeHost {
            zero_ino: true,
            ..ProbeHost::default()
        };
        let file = Path::new("/work/zero");
        zero_base.base.seed_file(file, b"a")?;
        let zero_memo = MemoHost::new(zero_base);
        assert_eq!(zero_memo.metadata(file, Follow::Yes)?.len, 1);
        zero_memo.write(file, b"bc", WriteMode::Append)?;
        assert_eq!(zero_memo.metadata(file, Follow::Yes)?.len, 3);
        recount(&zero_memo);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn native_in_place_append_preserves_unrelated_pending_scopes() -> HostResult<()> {
        let (_temp, base, root) = native_fixture()?;
        let out_dir = root.join("build");
        let glob_dir = root.join("src");
        let alias_dir = root.join("build_link");
        base.create_dir_all(&out_dir)?;
        base.create_dir_all(&glob_dir)?;
        base.symlink(&out_dir, &alias_dir)?;

        let out_file = out_dir.join("tablegen.inc");
        let alias_file = alias_dir.join("tablegen.inc");
        let hard_file = root.join("tablegen_hard.inc");
        base.write(&out_file, b"header\n", WriteMode::CreateNew)?;
        base.hard_link(&out_file, &hard_file)?;

        let mut glob_files = Vec::new();
        for idx in 0..24 {
            let file = glob_dir.join(format!("item_{idx}.cpp"));
            base.write(&file, b"int x;\n", WriteMode::CreateNew)?;
            glob_files.push(file);
        }

        let memo = MemoHost::from_shared(Arc::clone(&base));
        for file in &glob_files {
            assert_eq!(memo.metadata(file, Follow::No)?.len, 7);
        }
        let check_paths = [
            out_dir.clone(),
            alias_dir.clone(),
            out_file.clone(),
            alias_file.clone(),
            hard_file.clone(),
        ];
        assert_matches_base(&memo, &base, &check_paths);

        // Simulate repeated `file(APPEND)` calls (`create_dir_all` + `write(Append)`).
        for round in 0..8 {
            memo.create_dir_all(&out_dir)?;
            memo.write(
                &out_file,
                format!("entry_{round}\n").as_bytes(),
                WriteMode::Append,
            )?;
        }
        assert_matches_base(&memo, &base, &check_paths);
        // None of the unrelated glob entries were scanned or evicted.
        {
            let cache = memo.read_cache();
            for file in &glob_files {
                assert!(cache.store.holds_unresolved(file));
            }
        }
        recount(&memo);
        Ok(())
    }

    #[test]
    fn create_dir_all_propagates_underlying_host_errors_on_existing_dir() -> HostResult<()> {
        let base = ProbeHost {
            reject_create_dir_all: true,
            ..ProbeHost::default()
        };
        let guarded = Path::new("/work/guarded");
        let file = Path::new("/work/file");
        base.base.create_dir_all(guarded)?;
        base.base.seed_file(file, b"keep")?;

        let memo = MemoHost::new(base);
        assert_eq!(memo.metadata(guarded, Follow::Yes)?.kind, FileKind::Dir);
        assert_eq!(memo.metadata(file, Follow::Yes)?.len, 4);
        let charges_before = recount(&memo);

        assert!(matches!(
            memo.create_dir_all(guarded),
            Err(err) if err.kind == ErrorKind::PermissionDenied
        ));
        assert_eq!(memo.stats().invalidations, 0);
        assert_eq!(recount(&memo), charges_before);
        Ok(())
    }

    #[test]
    fn in_place_write_bumps_tracked_root_with_uncached_hard_link() -> HostResult<()> {
        let base = PureHost::default();
        let file_a = Path::new("/root_a/file");
        let hard_b = Path::new("/root_b/hl");
        base.seed_file(file_a, b"init")?;
        base.create_dir_all(Path::new("/root_b"))?;
        base.hard_link(file_a, hard_b)?;
        let mut unrelated = Vec::new();
        for idx in 0..16 {
            let path = Path::new("/root_c").join(format!("keep_{idx}"));
            base.seed_file(&path, b"x")?;
            unrelated.push(path);
        }

        let memo = MemoHost::new(base);
        // Never query `/root_b/hl`, so it is absent from `file_paths`.
        for path in &unrelated {
            assert_eq!(memo.metadata(path, Follow::No)?.len, 1);
        }
        let root_b_gen = memo.stable_generation_for(Path::new("/root_b"));
        assert!(root_b_gen.is_some());

        memo.write(file_a, b"-more", WriteMode::Append)?;
        assert_ne!(memo.stable_generation_for(Path::new("/root_b")), root_b_gen);
        assert_eq!(memo.metadata(hard_b, Follow::No)?.len, 9);

        // Unrelated cached entries stayed intact without scope resolution.
        {
            let cache = memo.read_cache();
            for path in &unrelated {
                assert!(cache.store.holds_unresolved(path));
            }
        }
        let hits_before = memo.stats().hits;
        for path in &unrelated {
            assert_eq!(memo.metadata(path, Follow::No)?.len, 1);
        }
        assert_eq!(memo.stats().hits, hits_before + 16);
        recount(&memo);
        Ok(())
    }

    #[test]
    fn symlink_pointing_to_atomic_tmp_replaced_invalidates_soundly() -> HostResult<()> {
        let base = ProbeHost {
            atomic_replace_writes: true,
            ..ProbeHost::default()
        };
        let target = Path::new("/work/replaced");
        let staging = Path::new("/work/replaced.atomic-tmp");
        base.base.seed_file(staging, b"old")?;
        base.base.symlink(staging, target)?;

        let memo = MemoHost::new(base);
        let before_yes = memo.metadata(target, Follow::Yes)?;
        assert_eq!(before_yes.len, 3);
        assert_eq!(memo.metadata(target, Follow::No)?.kind, FileKind::Symlink);
        assert_eq!(memo.metadata(staging, Follow::No)?.ino, before_yes.ino);
        assert_eq!(memo.canonicalize(target)?, staging);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 2);

        // Atomic write rewrites `staging` and renames it onto `target`, keeping
        // `Follow::Yes` identity identical while turning `target` into a regular
        // file and removing `staging` from `/work`.
        memo.write(target, b"updated-via-rename", WriteMode::Truncate)?;
        let after_no = memo.metadata(target, Follow::No)?;
        assert_eq!(after_no.kind, FileKind::File);
        assert_eq!(after_no.len, 18);
        assert_eq!(memo.metadata(target, Follow::Yes)?.len, 18);
        assert!(memo.metadata(staging, Follow::No).is_err());
        assert_eq!(memo.canonicalize(target)?, target);
        assert_eq!(memo.read_dir(Path::new("/work"))?.len(), 1);
        recount(&memo);
        Ok(())
    }
}
