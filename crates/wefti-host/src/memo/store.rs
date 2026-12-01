//! Bounded storage for cached queries, grouped by directory.
//!
//! A group holds the listing of one directory and the queries of the paths in
//! it. A host-mediated change removes what it can affect, which `scope` finds by
//! object identity.
//!
//! A change that no scope bounds, such as a process, starts a new epoch. A
//! result from an earlier epoch answers again only if it depends on names: a
//! listing or a not-found result. One fresh stat must then show that its
//! directory is the same object with the same times. All other results go to
//! the base again.
//!
//! A directory time proves this only if the directory did not change shortly
//! before its first query, because filesystem times have a limited resolution.
//!
//! A listing answers for a name only after a query shows that the directory
//! permits a search. A directory can permit a listing and refuse a lookup.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::scope::{Affected, Dirs, Identity, Scope, ScopeState};
use crate::{DirEntry, FileKind, FileTime, Follow, Host, HostError, HostResult, Metadata};

pub(super) const MAX_CACHE_ENTRIES: usize = 32_768;
pub(super) const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// One value can use at most this part of the cache.
const MAX_VALUE_BYTES: usize = MAX_CACHE_BYTES / 4;
/// The charge for one identity of a group scope: its copy in the scope and
/// its entry in the invalidation index.
const INDEX_BYTES_PER_ID: usize = 2 * size_of::<Identity>() + 2 * size_of::<usize>();

/// The time that must separate a directory change from a trusted query.
///
/// Some filesystems store whole seconds with a 2 second step. Network and
/// virtual filesystems, and clock corrections, can also move a time by a part
/// of a second, so the same margin applies to times with a fraction.
const TIME_MARGIN_NANOS: i128 = 2_000_000_000;

const NAMES_UNCHECKED: u8 = 0;
const NAMES_COMPLETE: u8 = 1;
const NAMES_PARTIAL: u8 = 2;

fn path_bytes(path: &OsStr) -> usize {
    path.as_encoded_bytes().len()
}

/// The heap size of one `Arc` that holds `len` bytes, with allocator rounding.
fn shared_bytes(len: usize) -> usize {
    len.saturating_add(2 * size_of::<usize>())
        .next_multiple_of(16)
}

/// The size of one slot of a hash table, with an allowance for its free slots.
const fn table_bytes<T>() -> usize {
    2 * size_of::<T>()
}

fn is_not_found(error: &HostError, path: &Path) -> bool {
    error.kind == ErrorKind::NotFound
        && *error == crate::error::SyntheticError::NotFound.at(Some(path))
}

fn error_bytes(error: &HostError) -> usize {
    size_of::<HostError>()
        + error.os_message.len()
        + error
            .path
            .as_deref()
            .map_or(0, |path| path_bytes(path.as_os_str()))
}

/// A cached metadata result.
#[derive(Clone)]
pub(super) enum Stat {
    Found(Arc<Metadata>),
    /// The usual not-found error, which the path rebuilds.
    Missing,
    Failed(Arc<HostError>),
}

impl Stat {
    /// Return the cacheable form of `result`, or `None` for a transient error.
    pub(super) fn new(path: &Path, result: &HostResult<Metadata>) -> Option<Self> {
        match result {
            Ok(metadata) => Some(Self::Found(Arc::new(metadata.clone()))),
            Err(error) if is_not_found(error, path) => Some(Self::Missing),
            Err(error) if error.kind == ErrorKind::NotFound => {
                Some(Self::Failed(Arc::new(error.clone())))
            }
            Err(_) => None,
        }
    }

    fn result(&self, path: &Path) -> HostResult<Metadata> {
        match self {
            Self::Found(metadata) => Ok(Metadata::clone(metadata)),
            Self::Missing => Err(crate::error::SyntheticError::NotFound.at(Some(path))),
            Self::Failed(error) => Err(HostError::clone(error)),
        }
    }

    fn metadata(&self) -> Option<&Metadata> {
        match self {
            Self::Found(metadata) => Some(metadata),
            Self::Missing | Self::Failed(_) => None,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Found(metadata) => shared_bytes(size_of_val(&**metadata)),
            Self::Missing => 0,
            Self::Failed(error) => error_bytes(error),
        }
    }
}

/// A cached canonical path.
#[derive(Clone)]
pub(super) enum Canonical {
    /// The canonical path is the spelling of the query.
    Same,
    Found(Arc<Path>),
    Missing,
    Failed(Arc<HostError>),
}

impl Canonical {
    pub(super) fn new(path: &Path, result: &HostResult<PathBuf>) -> Option<Self> {
        match result {
            Ok(real) if real.as_os_str() == path.as_os_str() => Some(Self::Same),
            Ok(real) => Some(Self::Found(Arc::from(real.as_path()))),
            Err(error) if is_not_found(error, path) => Some(Self::Missing),
            Err(error) if error.kind == ErrorKind::NotFound => {
                Some(Self::Failed(Arc::new(error.clone())))
            }
            Err(_) => None,
        }
    }

    fn result(&self, path: &Path) -> HostResult<PathBuf> {
        match self {
            Self::Same => Ok(path.to_path_buf()),
            Self::Found(real) => Ok(real.to_path_buf()),
            Self::Missing => Err(crate::error::SyntheticError::NotFound.at(Some(path))),
            Self::Failed(error) => Err(HostError::clone(error)),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Same | Self::Missing => 0,
            Self::Found(real) => shared_bytes(path_bytes(real.as_os_str())),
            Self::Failed(error) => error_bytes(error),
        }
    }
}

/// One query result for one path.
pub(super) enum Value {
    Follow(Stat),
    NoFollow(Stat),
    Canonical(Canonical),
}

/// The cached queries of one path.
#[derive(Default)]
struct Record {
    follow: Option<Stat>,
    no_follow: Option<Stat>,
    canonical: Option<Canonical>,
    /// The resolution of a path whose result depends on more than its name in
    /// its directory, for example through a final link.
    linked: Option<Box<ScopeState>>,
    epoch: u64,
    referenced: AtomicBool,
    serial: u64,
    bytes: usize,
}

impl Record {
    /// Return `true` if the record only states that the name does not exist.
    fn negative_only(&self) -> bool {
        self.linked.is_none()
            && self.follow.is_none()
            && self.canonical.is_none()
            && matches!(self.no_follow, Some(Stat::Missing))
    }

    /// Return `true` if a result shows that its directory permitted a lookup.
    fn proves_search(&self) -> bool {
        let looked_up = |stat: &Option<Stat>| matches!(stat, Some(Stat::Found(_) | Stat::Missing));
        looked_up(&self.follow)
            || looked_up(&self.no_follow)
            || matches!(
                self.canonical,
                Some(Canonical::Same | Canonical::Found(_) | Canonical::Missing)
            )
    }

    /// Return the distinct objects that the metadata results describe.
    fn objects(&self) -> [Option<Identity>; 2] {
        let object = |stat: &Option<Stat>| {
            stat.as_ref()
                .and_then(Stat::metadata)
                .and_then(Identity::of)
        };
        let no_follow = object(&self.no_follow);
        [
            no_follow,
            object(&self.follow).filter(|id| Some(*id) != no_follow),
        ]
    }

    /// Return `true` for a file that has other names.
    fn shared(&self) -> bool {
        [&self.follow, &self.no_follow].into_iter().any(|stat| {
            stat.as_ref()
                .and_then(Stat::metadata)
                .is_some_and(|meta| meta.kind != FileKind::Dir && meta.nlink > 1)
        })
    }

    /// Estimate the heap that the record and its index entries use.
    fn cost(&self, name: &OsStr) -> usize {
        let listed = usize::from(self.shared()) + usize::from(self.linked.is_some());
        table_bytes::<(Arc<OsStr>, Self)>()
            + table_bytes::<ClockItem>()
            + shared_bytes(path_bytes(name))
            + self.follow.as_ref().map_or(0, Stat::bytes)
            + self.no_follow.as_ref().map_or(0, Stat::bytes)
            + self.canonical.as_ref().map_or(0, Canonical::bytes)
            + self.objects().iter().flatten().count() * table_bytes::<(Identity, Slots)>()
            + listed * table_bytes::<Slot>()
            + self
                .linked
                .as_ref()
                .map_or(0, |_| 4 * size_of::<ScopeState>())
    }
}

/// One entry of a listing: the place of its name in the name buffer, and its kind.
#[derive(Clone, Copy)]
struct Entry {
    start: u32,
    len: u16,
    kind: FileKind,
}

/// The entries of one directory, with all names in one buffer.
struct Names {
    bytes: Box<[u8]>,
    /// The entries, in the order that the base gave.
    entries: Box<[Entry]>,
    /// Entry positions, in order of the name without ASCII case.
    order: Box<[u32]>,
    max_name_len: usize,
    ascii: bool,
}

impl Names {
    /// Pack `entries`, or return `None` if a name or the count is too large.
    fn new(entries: &[DirEntry]) -> Option<Self> {
        let total = entries
            .iter()
            .try_fold(0_usize, |sum, entry| sum.checked_add(entry.name.len()))?;
        u32::try_from(total).ok()?;
        u32::try_from(entries.len()).ok()?;
        let mut bytes = Vec::with_capacity(total);
        let mut packed = Vec::with_capacity(entries.len());
        for entry in entries {
            packed.push(Entry {
                start: u32::try_from(bytes.len()).ok()?,
                len: u16::try_from(entry.name.len()).ok()?,
                kind: entry.kind,
            });
            bytes.extend_from_slice(&entry.name);
        }
        let mut names = Self {
            bytes: bytes.into_boxed_slice(),
            entries: packed.into_boxed_slice(),
            order: Box::default(),
            max_name_len: entries.iter().map(|e| e.name.len()).max().unwrap_or(0),
            ascii: entries.iter().all(|entry| entry.name.is_ascii()),
        };
        let mut order: Vec<u32> = (0..u32::try_from(entries.len()).ok()?).collect();
        order.sort_unstable_by(|&left, &right| fold(names.name(left)).cmp(fold(names.name(right))));
        names.order = order.into_boxed_slice();
        Some(names)
    }

    fn name_of(&self, entry: Entry) -> &[u8] {
        let start = entry.start as usize;
        self.bytes
            .get(start..start.saturating_add(usize::from(entry.len)))
            .unwrap_or_default()
    }

    /// Return the name of the entry at position `at`.
    fn name(&self, at: u32) -> &[u8] {
        self.entries
            .get(at as usize)
            .map_or(&[][..], |entry| self.name_of(*entry))
    }

    fn to_vec(&self) -> Vec<DirEntry> {
        self.entries
            .iter()
            .map(|entry| DirEntry {
                name: self.name_of(*entry).into(),
                kind: entry.kind,
            })
            .collect()
    }

    /// Return the positions of the entries whose names equal `name` without ASCII case.
    fn folded<'a>(&'a self, name: &'a [u8]) -> impl Iterator<Item = u32> + 'a {
        let start = self
            .order
            .partition_point(|&at| fold(self.name(at)).lt(fold(name)));
        self.order
            .iter()
            .skip(start)
            .copied()
            .take_while(move |&at| self.name(at).eq_ignore_ascii_case(name))
    }

    fn heap_bytes(&self) -> usize {
        self.bytes
            .len()
            .next_multiple_of(16)
            .saturating_add(self.entries.len().saturating_mul(size_of::<Entry>()))
            .saturating_add(self.order.len().saturating_mul(size_of::<u32>()))
    }
}

/// The entries of one directory.
pub(super) struct Listing {
    result: Result<Names, Arc<HostError>>,
    /// Whether an absent name proves that the path does not exist.
    complete: AtomicU8,
    /// Whether a lookup in the directory succeeded.
    searchable: bool,
    epoch: u64,
    referenced: AtomicBool,
    serial: u64,
    bytes: usize,
}

fn fold(name: &[u8]) -> impl Iterator<Item = u8> + '_ {
    name.iter().map(u8::to_ascii_lowercase)
}

impl Listing {
    /// Return the cacheable form of `result`, or `None` for a transient error or
    /// a listing that is too large.
    pub(super) fn new(result: &HostResult<Vec<DirEntry>>) -> Option<Self> {
        let result = match result {
            Ok(entries) => Ok(Names::new(entries)?),
            Err(error) if error.kind == ErrorKind::NotFound => Err(Arc::new(error.clone())),
            Err(_) => return None,
        };
        Some(Self {
            result,
            complete: AtomicU8::new(NAMES_UNCHECKED),
            searchable: false,
            epoch: 0,
            referenced: AtomicBool::new(false),
            serial: 0,
            bytes: 0,
        })
    }

    pub(super) fn result(&self) -> HostResult<Vec<DirEntry>> {
        match &self.result {
            Ok(names) => Ok(names.to_vec()),
            Err(error) => Err(HostError::clone(error)),
        }
    }

    /// Return the kind of the entry with exactly this spelling.
    pub(super) fn kind_of(&self, name: &[u8]) -> Option<FileKind> {
        let names = self.result.as_ref().ok()?;
        names
            .folded(name)
            .find(|&at| names.name(at) == name)
            .and_then(|at| names.entries.get(at as usize))
            .map(|entry| entry.kind)
    }

    /// Return `true` if the listing can answer for the names in its directory.
    pub(super) fn searchable(&self) -> bool {
        self.searchable
    }

    /// Return `true` if no entry can have this ASCII name, in any case.
    pub(super) fn lacks(&self, name: &[u8]) -> bool {
        // Use an observed length or the minimum filename length that POSIX supports.
        self.result.as_ref().is_ok_and(|names| {
            names.ascii
                && name.len() <= names.max_name_len.max(14)
                && names.folded(name).next().is_none()
        })
    }

    /// Return whether absent names prove absence, or `None` before a check.
    pub(super) fn complete(&self) -> Option<bool> {
        match self.complete.load(Ordering::Relaxed) {
            NAMES_UNCHECKED => None,
            state => Some(state == NAMES_COMPLETE),
        }
    }

    pub(super) fn set_complete(&self, complete: bool) {
        let state = if complete {
            NAMES_COMPLETE
        } else {
            NAMES_PARTIAL
        };
        self.complete.store(state, Ordering::Relaxed);
    }

    fn cost(&self, dir: &OsStr) -> usize {
        let entries = self
            .result
            .as_ref()
            .map_or_else(|error| error_bytes(error), Names::heap_bytes);
        entries.saturating_add(size_of::<Self>() + table_bytes::<ClockItem>() + path_bytes(dir))
    }
}

/// The state of a directory that a change to its names always changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    id: Identity,
    mtime: FileTime,
    ctime: FileTime,
}

impl Stamp {
    pub(super) fn of(metadata: &Metadata) -> Option<Self> {
        (metadata.kind == FileKind::Dir)
            .then_some(())
            .and_then(|()| {
                Some(Self {
                    id: Identity::of(metadata)?,
                    mtime: metadata.mtime,
                    ctime: metadata.ctime?,
                })
            })
    }

    /// Return `true` if the directory did not change shortly before `born` or
    /// at any later time.
    fn settled_before(&self, born: FileTime) -> bool {
        let nanos = |time: FileTime| i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos);
        nanos(self.mtime.max(self.ctime)) + TIME_MARGIN_NANOS <= nanos(born)
    }
}

/// The resolution of the directory of a group in one epoch.
struct GroupScope {
    epoch: u64,
    scope: Option<Scope>,
    /// The keys of the group in `Store::index`: `Scope::identities`.
    ids: Box<[Identity]>,
}

/// The cached queries for one directory spelling.
struct Group {
    records: HashMap<Arc<OsStr>, Record>,
    listing: Option<Box<Listing>>,
    /// A time before every query in the group. `None` after a host-mediated
    /// change to the directory, because a later stamp cannot cover old results.
    born: Option<FileTime>,
    stamp: Option<Stamp>,
    /// The last epoch in which the stamp matched, or the group started. Names
    /// from earlier epochs are current in this epoch.
    checked: u64,
    /// The last epoch that added a result.
    added: u64,
    /// The group waits for its first directory stamp, at the end of an epoch.
    unstamped: bool,
    scope: Option<Box<GroupScope>>,
    /// The charge for `scope`.
    scope_bytes: usize,
}

impl Group {
    /// Estimate the heap of the group without its listing and records.
    fn cost(dir: &OsStr) -> usize {
        // A table with records starts with room for several of them.
        table_bytes::<(Arc<OsStr>, Self)>()
            + shared_bytes(path_bytes(dir))
            + table_bytes::<(Arc<OsStr>, Record)>()
    }

    fn is_empty(&self) -> bool {
        self.records.is_empty() && self.listing.is_none()
    }

    /// Return `true` if the group can answer a query in `epoch` now.
    fn live(&self, epoch: u64) -> bool {
        self.checked == epoch || self.added == epoch
    }

    fn revalidatable(&self) -> bool {
        self.listing.is_some() || self.records.values().any(|record| record.negative_only())
    }
}

/// A record: the directory spelling and the name in it. A path in another
/// spelling uses the full path as the name.
type Slot = (Arc<OsStr>, Arc<OsStr>);

/// The records that describe one object. Most objects have one.
enum Slots {
    One(Slot),
    Many(BTreeSet<Slot>),
}

impl Slots {
    fn insert(&mut self, slot: Slot) {
        match self {
            Self::One(first) if *first == slot => {}
            Self::One(first) => *self = Self::Many([first.clone(), slot].into()),
            Self::Many(all) => {
                all.insert(slot);
            }
        }
    }

    /// Remove a record, and return `true` if no record remains.
    fn remove(&mut self, slot: &Slot) -> bool {
        match self {
            Self::One(first) => first == slot,
            Self::Many(all) => {
                all.remove(slot);
                all.is_empty()
            }
        }
    }

    fn to_vec(&self) -> Vec<Slot> {
        match self {
            Self::One(slot) => vec![slot.clone()],
            Self::Many(all) => all.iter().cloned().collect(),
        }
    }
}

/// A record, or with no name a listing, in eviction order.
type ClockItem = (Arc<OsStr>, Option<Arc<OsStr>>, u64);

/// Split a path into the group of its directory and the record name.
pub(super) fn split(path: &Path) -> (&OsStr, &OsStr) {
    let raw = path.as_os_str();
    let (Some(parent), name) = (path.parent(), path.file_name()) else {
        return (OsStr::new(""), raw);
    };
    let dir = parent.as_os_str();
    let Some(name) = name else {
        return (dir, raw);
    };
    let bytes = raw.as_encoded_bytes();
    let dir_bytes = dir.as_encoded_bytes();
    let tail = name.as_encoded_bytes();
    let separator = usize::from(
        !dir_bytes.is_empty() && !dir_bytes.ends_with(b"/") && !dir_bytes.ends_with(b"\\"),
    );
    // `parent` and `file_name` drop dot components and trailing separators.
    let exact = bytes.len() == dir_bytes.len() + separator + tail.len()
        && bytes.starts_with(dir_bytes)
        && bytes.ends_with(tail);
    (dir, if exact { name } else { raw })
}

fn record_path(slot: &Slot) -> PathBuf {
    // `join` returns an absolute name, which is a full path, unchanged.
    Path::new(&*slot.0).join(&*slot.1)
}

/// The answer of the cache for one query.
pub(super) enum Peek<T> {
    Hit(T),
    /// A fresh stat of this directory can make the answer valid again.
    Stale(Arc<OsStr>),
    Miss,
}

#[derive(Default)]
pub(super) struct Store {
    groups: HashMap<Arc<OsStr>, Group>,
    /// The live groups with a scope from the epoch `indexed`, by each identity
    /// that the scope depends on. A change visits only the groups of its keys.
    index: HashMap<Identity, HashSet<Arc<OsStr>>>,
    /// The epoch of `index`. In another epoch, the next change visits all groups.
    indexed: Option<u64>,
    /// The groups that became live after the last change of the epoch
    /// `indexed`. They have no scope from that epoch yet.
    fresh: HashSet<Arc<OsStr>>,
    /// The records whose metadata describes each object.
    objects: HashMap<Identity, Slots>,
    linked: HashSet<Slot>,
    shared: HashSet<Slot>,
    clock: VecDeque<ClockItem>,
    serial: u64,
    entries: usize,
    bytes: usize,
}

impl Store {
    /// Return `true` if the store holds no group.
    pub(super) fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Return the number of cached records and listings.
    #[cfg(test)]
    pub(super) fn entries(&self) -> usize {
        self.entries
    }

    /// Return the charged size of the cache.
    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Return `true` if `path` has a record that no change had to resolve.
    #[cfg(test)]
    pub(super) fn holds_unresolved(&self, path: &Path) -> bool {
        let (dir, name) = split(path);
        self.groups
            .get(dir)
            .and_then(|group| group.records.get(name))
            .is_some_and(|record| {
                record
                    .linked
                    .as_deref()
                    .is_none_or(|state| matches!(state, ScopeState::Pending))
            })
    }

    #[cfg(all(test, unix))]
    pub(super) fn holds_listing(&self, dir: &Path) -> bool {
        self.groups
            .get(dir.as_os_str())
            .is_some_and(|group| group.listing.is_some())
    }

    /// Recount the charges from the retained values.
    #[cfg(test)]
    pub(super) fn recount(&self) -> (usize, usize) {
        let mut entries = 0;
        let mut bytes = 0;
        #[expect(
            clippy::iter_over_hash_type,
            reason = "The sums do not depend on the order."
        )]
        for (dir, group) in &self.groups {
            entries += group.records.len() + usize::from(group.listing.is_some());
            bytes += Group::cost(dir);
            bytes += group.records.values().map(|r| r.bytes).sum::<usize>();
            bytes += group.listing.as_ref().map_or(0, |listing| listing.bytes);
            bytes += group.scope_bytes;
        }
        assert_eq!((self.entries, self.bytes), (entries, bytes));
        (entries, bytes)
    }

    fn peek_record<T>(
        &self,
        path: &Path,
        epoch: u64,
        value: impl FnOnce(&Record) -> Option<HostResult<T>>,
    ) -> Peek<HostResult<T>> {
        let (dir, name) = split(path);
        let Some((dir, group)) = self.groups.get_key_value(dir) else {
            return Peek::Miss;
        };
        let Some(record) = group.records.get(name) else {
            return Peek::Miss;
        };
        if record.epoch != epoch {
            if !record.negative_only() {
                return Peek::Miss;
            }
            if group.checked != epoch {
                return if group.stamp.is_some() {
                    Peek::Stale(Arc::clone(dir))
                } else {
                    Peek::Miss
                };
            }
        }
        value(record).map_or(Peek::Miss, |result| {
            record.referenced.store(true, Ordering::Relaxed);
            Peek::Hit(result)
        })
    }

    pub(super) fn peek_stat(
        &self,
        path: &Path,
        follow: Follow,
        epoch: u64,
    ) -> Peek<HostResult<Metadata>> {
        self.peek_record(path, epoch, |record| {
            let stat = match follow {
                Follow::No => record.no_follow.as_ref(),
                // Without a link, `stat` and `lstat` give the same answer.
                Follow::Yes => record.follow.as_ref().or_else(|| {
                    record.no_follow.as_ref().filter(|stat| {
                        cfg!(unix)
                            && match stat {
                                Stat::Found(meta) => meta.kind != FileKind::Symlink,
                                Stat::Missing => true,
                                Stat::Failed(_) => false,
                            }
                    })
                }),
            };
            stat.map(|stat| stat.result(path))
        })
    }

    pub(super) fn peek_canonical(&self, path: &Path, epoch: u64) -> Peek<HostResult<PathBuf>> {
        self.peek_record(path, epoch, |record| {
            record.canonical.as_ref().map(|real| real.result(path))
        })
    }

    pub(super) fn peek_listing(&self, dir: &OsStr, epoch: u64) -> Peek<&Listing> {
        let Some((dir, group)) = self.groups.get_key_value(dir) else {
            return Peek::Miss;
        };
        let Some(listing) = group.listing.as_deref() else {
            return Peek::Miss;
        };
        if listing.epoch != epoch && group.checked != epoch {
            return if group.stamp.is_some() {
                Peek::Stale(Arc::clone(dir))
            } else {
                Peek::Miss
            };
        }
        listing.referenced.store(true, Ordering::Relaxed);
        Peek::Hit(listing)
    }

    /// Return the group of `dir`, ready for a result from a query after `born`.
    fn group(&mut self, dir: &OsStr, born: FileTime, epoch: u64) -> Arc<OsStr> {
        if let Some((key, group)) = self.groups.get_key_value(dir) {
            let key = Arc::clone(key);
            // Without a stamp, names from an earlier epoch can never answer
            // again, and a new stamp must not cover them.
            if group.live(epoch) || group.stamp.is_some() {
                if !group.live(epoch) {
                    self.fresh.insert(Arc::clone(&key));
                }
                if let Some(group) = self.groups.get_mut(dir) {
                    group.born = group.born.map(|first| first.min(born));
                    group.added = epoch;
                }
                return key;
            }
            self.remove_group(&key);
        }
        let key: Arc<OsStr> = Arc::from(dir);
        self.bytes = self.bytes.saturating_add(Group::cost(dir));
        self.groups.insert(
            Arc::clone(&key),
            Group {
                records: HashMap::new(),
                listing: None,
                born: Some(born),
                stamp: None,
                checked: epoch,
                added: epoch,
                unstamped: true,
                scope: None,
                scope_bytes: 0,
            },
        );
        self.fresh.insert(Arc::clone(&key));
        key
    }

    /// Add one result of a query that started after `born`. Keep an earlier
    /// result of the same query.
    pub(super) fn insert(
        &mut self,
        path: &Path,
        value: Value,
        linked: bool,
        born: FileTime,
        epoch: u64,
    ) {
        let (dir, name) = split(path);
        let full = name == path.as_os_str();
        let dir = self.group(dir, born, epoch);
        let existing = self
            .groups
            .get(&dir)
            .and_then(|group| group.records.get_key_value(name))
            .map(|(name, _)| Arc::clone(name));
        let (name, mut record) = match existing {
            Some(name) => {
                let record = self.take_record(&(Arc::clone(&dir), Arc::clone(&name)));
                (
                    name,
                    record.filter(|r| r.epoch == epoch).unwrap_or_default(),
                )
            }
            None => (Arc::from(name), Record::default()),
        };
        record.epoch = epoch;
        match value {
            Value::Follow(stat) => record.follow = record.follow.or(Some(stat)),
            Value::NoFollow(stat) => record.no_follow = record.no_follow.or(Some(stat)),
            Value::Canonical(real) => record.canonical = record.canonical.or(Some(real)),
        }
        // An object without an identity, or another spelling, needs its own resolution.
        let anonymous = [&record.follow, &record.no_follow].into_iter().any(|stat| {
            stat.as_ref()
                .and_then(Stat::metadata)
                .is_some_and(|meta| Identity::of(meta).is_none())
        });
        if (linked || full || anonymous) && record.linked.is_none() {
            record.linked = Some(Box::default());
        }
        self.put_record((dir, name), record, born, epoch);
    }

    fn put_record(&mut self, slot: Slot, mut record: Record, born: FileTime, epoch: u64) {
        record.bytes = record.cost(&slot.1);
        if !self.make_room(record.bytes.saturating_add(Group::cost(&slot.0))) {
            self.drop_if_empty(&slot.0);
            return;
        }
        // Eviction can remove the group.
        let dir = self.group(&slot.0, born, epoch);
        self.serial += 1;
        record.serial = self.serial;
        for id in record.objects().into_iter().flatten() {
            self.objects
                .entry(id)
                .and_modify(|slots| slots.insert(slot.clone()))
                .or_insert_with(|| Slots::One(slot.clone()));
        }
        if record.linked.is_some() {
            self.linked.insert(slot.clone());
        }
        if record.shared() {
            self.shared.insert(slot.clone());
        }
        self.entries += 1;
        self.bytes = self.bytes.saturating_add(record.bytes);
        self.clock
            .push_back((Arc::clone(&dir), Some(Arc::clone(&slot.1)), record.serial));
        if let Some(group) = self.groups.get_mut(&dir) {
            if record.proves_search()
                && let Some(listing) = group.listing.as_deref_mut()
            {
                listing.searchable = true;
            }
            group.records.insert(slot.1, record);
        }
    }

    /// Add or replace the listing of `dir` from a query that started after `born`.
    pub(super) fn insert_listing(
        &mut self,
        dir: &OsStr,
        mut listing: Listing,
        born: FileTime,
        epoch: u64,
    ) {
        listing.bytes = listing.cost(dir);
        listing.epoch = epoch;
        if listing.result.is_ok() {
            // A directory can be listed only if its parent permits a search.
            self.mark_searchable(Path::new(dir).parent());
        }
        let current = self
            .groups
            .get(dir)
            .and_then(|group| group.listing.as_ref())
            .is_some_and(|listing| listing.epoch == epoch);
        if current || !self.make_room(listing.bytes.saturating_add(Group::cost(dir))) {
            return;
        }
        let dir = self.group(dir, born, epoch);
        self.take_listing(&dir);
        self.serial += 1;
        listing.serial = self.serial;
        self.entries += 1;
        self.bytes = self.bytes.saturating_add(listing.bytes);
        self.clock
            .push_back((Arc::clone(&dir), None, listing.serial));
        if let Some(group) = self.groups.get_mut(&dir) {
            listing.searchable |= group
                .records
                .values()
                .any(|record| record.epoch == epoch && record.proves_search());
            group.listing = Some(Box::new(listing));
        }
    }

    fn mark_searchable(&mut self, dir: Option<&Path>) {
        if let Some(listing) = dir
            .and_then(|dir| self.groups.get_mut(dir.as_os_str()))
            .and_then(|group| group.listing.as_deref_mut())
        {
            listing.searchable = true;
        }
    }

    /// Evict until one more value of `bytes` fits. Use second chances: a value
    /// that was read since its last turn stays for one more turn.
    fn make_room(&mut self, bytes: usize) -> bool {
        if bytes > MAX_VALUE_BYTES {
            return false;
        }
        // Removed values leave items behind. Keep their number bounded.
        if self.clock.len() > 2 * self.entries + 1024 {
            let groups = &self.groups;
            self.clock.retain(|(dir, name, serial)| {
                groups.get(dir).is_some_and(|group| match name {
                    Some(name) => group
                        .records
                        .get(name)
                        .is_some_and(|record| record.serial == *serial),
                    None => group
                        .listing
                        .as_ref()
                        .is_some_and(|listing| listing.serial == *serial),
                })
            });
            self.clock.shrink_to(2 * self.clock.len() + 1024);
        }
        while self.entries >= MAX_CACHE_ENTRIES
            || self.bytes.saturating_add(bytes) > MAX_CACHE_BYTES
        {
            let Some((dir, name, serial)) = self.clock.pop_front() else {
                return false;
            };
            let Some(group) = self.groups.get(&dir) else {
                continue;
            };
            let referenced = match &name {
                Some(name) => group
                    .records
                    .get(name)
                    .filter(|record| record.serial == serial)
                    .map(|record| record.referenced.swap(false, Ordering::Relaxed)),
                None => group
                    .listing
                    .as_ref()
                    .filter(|listing| listing.serial == serial)
                    .map(|listing| listing.referenced.swap(false, Ordering::Relaxed)),
            };
            match (referenced, name) {
                (None, _) => {}
                (Some(true), name) => self.clock.push_back((dir, name, serial)),
                (Some(false), Some(name)) => {
                    self.remove_record(&(dir, name));
                }
                (Some(false), None) => {
                    self.take_listing(&dir);
                    self.drop_if_empty(&dir);
                }
            }
        }
        true
    }

    /// Remove a record and its index entries, but keep an empty group.
    fn take_record(&mut self, slot: &Slot) -> Option<Record> {
        let record = self.groups.get_mut(&slot.0)?.records.remove(&slot.1)?;
        self.forget(slot, &record);
        Some(record)
    }

    fn forget(&mut self, slot: &Slot, record: &Record) {
        self.entries -= 1;
        self.bytes -= record.bytes;
        for id in record.objects().into_iter().flatten() {
            if self
                .objects
                .get_mut(&id)
                .is_some_and(|slots| slots.remove(slot))
            {
                self.objects.remove(&id);
            }
        }
        self.linked.remove(slot);
        self.shared.remove(slot);
    }

    fn remove_record(&mut self, slot: &Slot) {
        self.take_record(slot);
        self.drop_if_empty(&slot.0);
    }

    fn take_listing(&mut self, dir: &OsStr) {
        if let Some(listing) = self.groups.get_mut(dir).and_then(|g| g.listing.take()) {
            self.entries -= 1;
            self.bytes -= listing.bytes;
        }
    }

    fn drop_if_empty(&mut self, dir: &OsStr) {
        if self.groups.get(dir).is_some_and(Group::is_empty)
            && let Some(group) = self.groups.remove(dir)
        {
            self.bytes -= Group::cost(dir) + group.scope_bytes;
            self.unindex(dir, &group);
        }
    }

    /// Remove a group that leaves `groups` from `index` and `fresh`.
    fn unindex(&mut self, dir: &OsStr, group: &Group) {
        self.fresh.remove(dir);
        let Some(held) = group
            .scope
            .as_deref()
            .filter(|held| Some(held.epoch) == self.indexed)
        else {
            return;
        };
        for id in &held.ids {
            if let Some(dirs) = self.index.get_mut(id) {
                dirs.remove(dir);
                if dirs.is_empty() {
                    self.index.remove(id);
                }
            }
        }
    }

    pub(super) fn remove_group(&mut self, dir: &Arc<OsStr>) {
        let Some(group) = self.groups.remove(dir) else {
            return;
        };
        self.bytes -= Group::cost(dir) + group.scope_bytes;
        self.unindex(dir, &group);
        if let Some(listing) = &group.listing {
            self.entries -= 1;
            self.bytes -= listing.bytes;
        }
        #[expect(
            clippy::iter_over_hash_type,
            reason = "Each record leaves the indexes independently."
        )]
        for (name, record) in &group.records {
            self.forget(&(Arc::clone(dir), Arc::clone(name)), record);
        }
    }

    /// Remove the metadata of every name of the regular file `id`.
    pub(super) fn evict_object(&mut self, id: Identity) {
        let slots = self.objects.get(&id).map(Slots::to_vec).unwrap_or_default();
        for slot in slots {
            self.remove_record(&slot);
        }
    }

    /// Return the groups that a change with the effects `affected` must visit,
    /// and `true` if they are all groups.
    ///
    /// The first change of an epoch visits every group, because each live
    /// group needs a scope from that epoch. Each later change of the epoch
    /// visits the groups that became live since the change before it, and the
    /// indexed groups that share an identity with `affected.keys()`. A group
    /// that `retain_unaffected` would change is always in one of these sets,
    /// because `Scope::identities` holds every identity that the predicates
    /// compare. The other groups stay unchanged, so the result is the same as
    /// a visit of all groups.
    fn groups_to_visit(&mut self, affected: &Affected, epoch: u64) -> (Vec<Arc<OsStr>>, bool) {
        if self.indexed != Some(epoch) {
            self.index.clear();
            self.fresh.clear();
            self.indexed = Some(epoch);
            return (self.groups.keys().cloned().collect(), true);
        }
        let mut visit: HashSet<Arc<OsStr>> = std::mem::take(&mut self.fresh);
        for key in affected.keys() {
            if let Some(dirs) = self.index.get(&key) {
                visit.extend(dirs.iter().cloned());
            }
        }
        (visit.into_iter().collect(), false)
    }

    /// Check that `visit` holds every group that a visit of all groups would
    /// change, in the same epoch.
    #[cfg(test)]
    fn check_visit(&self, visit: &[Arc<OsStr>], affected: &Affected, epoch: u64) {
        let visit: HashSet<&Arc<OsStr>> = visit.iter().collect();
        #[expect(
            clippy::iter_over_hash_type,
            reason = "Each group is checked independently."
        )]
        for (dir, group) in &self.groups {
            if visit.contains(dir) {
                continue;
            }
            // A group that is not live and has a stamp is not changed.
            if !group.live(epoch) {
                assert!(group.stamp.is_some(), "unvisited stale group {dir:?}");
                continue;
            }
            let held = group.scope.as_deref().filter(|held| held.epoch == epoch);
            let Some(scope) = held.and_then(|held| held.scope.as_ref()) else {
                panic!("unvisited live group without a scope {dir:?}");
            };
            assert!(
                !scope.path_depends_on(affected) && scope.changed_listing(affected).is_none(),
                "unvisited affected group {dir:?}"
            );
        }
    }

    /// Remove only what a change with the effects `affected` can change.
    pub(super) fn retain_unaffected<H: Host + ?Sized>(
        &mut self,
        base: &H,
        dirs: &mut Dirs,
        affected: &Affected,
        epoch: u64,
    ) {
        let mut dropped = Vec::new();
        let mut stale_names = Vec::new();
        let mut stale_listings = Vec::new();
        let (visit, full) = self.groups_to_visit(affected, epoch);
        #[cfg(test)]
        self.check_visit(&visit, affected, epoch);
        for dir in visit {
            let Some(group) = self.groups.get_mut(&dir) else {
                continue;
            };
            if !group.live(epoch) {
                // Only a matching stamp can make the group answer again, and
                // a change to the names in its directory changes that stamp.
                if group.stamp.is_none() {
                    dropped.push(dir);
                }
                continue;
            }
            let mut new_scope = false;
            if group.scope.as_ref().is_none_or(|held| held.epoch != epoch) {
                let scope = dirs.locate(base, Path::new(&*dir));
                let ids: Box<[Identity]> = scope
                    .as_ref()
                    .map(Scope::identities)
                    .unwrap_or_default()
                    .into();
                let bytes = size_of::<GroupScope>()
                    + scope.as_ref().map_or(0, Scope::heap_bytes)
                    + ids.len().saturating_mul(INDEX_BYTES_PER_ID);
                self.bytes = (self.bytes - group.scope_bytes).saturating_add(bytes);
                group.scope_bytes = bytes;
                group.scope = Some(Box::new(GroupScope { epoch, scope, ids }));
                new_scope = true;
            }
            if (new_scope || full)
                && let Some(held) = group.scope.as_deref()
                && held.scope.is_some()
            {
                for id in &held.ids {
                    self.index.entry(*id).or_default().insert(Arc::clone(&dir));
                }
            }
            let Some(scope) = group.scope.as_ref().and_then(|held| held.scope.as_ref()) else {
                dropped.push(dir);
                continue;
            };
            if scope.path_depends_on(affected) {
                dropped.push(dir);
            } else if let Some(id) = scope.changed_listing(affected) {
                stale_listings.push(Arc::clone(&dir));
                stale_names.extend(
                    group
                        .records
                        .keys()
                        .filter(|name| {
                            Path::new(name).is_absolute()
                                || affected.changes_name(id, name.as_encoded_bytes())
                        })
                        .map(|name| (Arc::clone(&dir), Arc::clone(name))),
                );
                // A later stamp would not prove anything about the kept results.
                group.born = None;
                group.stamp = None;
            }
        }
        for dir in dropped {
            self.remove_group(&dir);
        }
        for dir in stale_listings {
            self.take_listing(&dir);
            self.drop_if_empty(&dir);
        }
        for slot in stale_names {
            self.remove_record(&slot);
        }
        for id in affected.objects() {
            self.evict_object(id);
        }
        let linked: Vec<Slot> = self.linked.iter().cloned().collect();
        for slot in linked {
            let survives = self
                .groups
                .get_mut(&slot.0)
                .and_then(|group| group.records.get_mut(&slot.1))
                // A record from an earlier epoch cannot answer again.
                .filter(|record| record.epoch == epoch)
                .and_then(|record| record.linked.as_deref_mut())
                .is_some_and(|state| {
                    state.survives(dirs, base, &record_path(&slot), affected, false)
                });
            if !survives {
                self.remove_record(&slot);
            }
        }
        if affected.has_trees() {
            // A process can write a file through any of its names.
            let shared: Vec<Slot> = self.shared.iter().cloned().collect();
            for slot in shared {
                self.remove_record(&slot);
            }
        }
        // The new scopes can exceed the limit.
        self.make_room(0);
    }

    /// Record the current state of each new directory, before the epoch ends.
    pub(super) fn stamp<H: Host + ?Sized>(&mut self, base: &H) {
        let track = base.directory_times_track_names();
        #[expect(
            clippy::iter_over_hash_type,
            reason = "Each group gets its stamp independently."
        )]
        for (dir, group) in &mut self.groups {
            if !std::mem::take(&mut group.unstamped) || !track {
                continue;
            }
            let Some(born) = group.born.filter(|_| group.revalidatable()) else {
                continue;
            };
            group.stamp = base
                .metadata_fresh(Path::new(dir), Follow::Yes)
                .ok()
                .as_ref()
                .and_then(Stamp::of)
                .filter(|stamp| stamp.settled_before(born));
        }
    }

    /// Make a group current if its directory still has the recorded state.
    pub(super) fn revalidate(&mut self, dir: &Arc<OsStr>, current: Option<Stamp>, epoch: u64) {
        let Some(group) = self.groups.get_mut(dir) else {
            return;
        };
        if group.checked == epoch {
            return;
        }
        if current.is_some() && group.stamp == current {
            group.checked = epoch;
            self.fresh.insert(Arc::clone(dir));
        } else {
            self.remove_group(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_exact_spellings_into_directory_and_name() {
        for (path, dir, name) in [
            ("/a/b", "/a", "b"),
            ("/b", "/", "b"),
            ("/a/b/", "/a", "/a/b/"),
            ("/a//b", "/a", "/a//b"),
        ] {
            assert_eq!(
                split(Path::new(path)),
                (OsStr::new(dir), OsStr::new(name)),
                "{path}"
            );
        }
        assert_eq!(split(Path::new("/")), (OsStr::new(""), OsStr::new("/")));
    }

    #[test]
    fn finds_exact_and_folded_names_in_an_unordered_listing() -> HostResult<()> {
        let entry = |name: &str, kind| DirEntry {
            name: name.into(),
            kind,
        };
        let listing = Listing::new(&Ok(vec![
            entry("zeta", FileKind::File),
            entry("Alpha", FileKind::Dir),
            entry("beta", FileKind::Symlink),
        ]))
        .ok_or_else(|| HostError::unsupported("Expected a listing."))?;
        assert_eq!(listing.kind_of(b"Alpha"), Some(FileKind::Dir));
        assert_eq!(listing.kind_of(b"alpha"), None);
        assert!(!listing.lacks(b"ALPHA"));
        assert_eq!(listing.kind_of(b"beta"), Some(FileKind::Symlink));
        assert_eq!(listing.kind_of(b"zeta"), Some(FileKind::File));
        assert!(listing.lacks(b"gamma"));
        assert!(!listing.lacks(&[b'x'; 15]));
        Ok(())
    }

    #[test]
    fn trusts_only_times_that_are_older_than_the_first_query() -> HostResult<()> {
        let at = |secs, nanos| FileTime { secs, nanos };
        let stamp = |time: FileTime| {
            Stamp::of(&Metadata {
                kind: FileKind::Dir,
                len: 0,
                mode: 0o755,
                mtime: time,
                ctime: Some(time),
                atime: time,
                dev: 1,
                ino: 1,
                nlink: 2,
                owner: None,
            })
            .ok_or_else(|| HostError::unsupported("Expected a directory stamp."))
        };
        // A time with a fraction can still be off by a part of a second on a
        // network filesystem or after a clock correction.
        let fine = stamp(at(10, 5))?;
        assert!(!fine.settled_before(at(10, 200_000_000)));
        assert!(!fine.settled_before(at(11, 999_999_999)));
        assert!(fine.settled_before(at(12, 5)));
        assert!(!fine.settled_before(at(9, 0)));
        // Whole seconds can come from a filesystem with a 2 second step.
        let coarse = stamp(at(10, 0))?;
        assert!(!coarse.settled_before(at(11, 0)));
        assert!(coarse.settled_before(at(12, 0)));
        Ok(())
    }

    #[test]
    fn uses_the_wide_margin_when_one_time_has_no_fraction() -> HostResult<()> {
        let at = |secs, nanos| FileTime { secs, nanos };
        let stamp = Stamp::of(&Metadata {
            kind: FileKind::Dir,
            len: 0,
            mode: 0o755,
            // A coarse modification time and a fine change time.
            mtime: at(10, 0),
            ctime: Some(at(10, 300_000_000)),
            atime: at(10, 0),
            dev: 1,
            ino: 1,
            nlink: 2,
            owner: None,
        })
        .ok_or_else(|| HostError::unsupported("Expected a directory stamp."))?;
        assert!(!stamp.settled_before(at(11, 0)));
        assert!(!stamp.settled_before(at(12, 299_999_999)));
        assert!(stamp.settled_before(at(12, 300_000_000)));
        Ok(())
    }
}
