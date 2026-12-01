//! Object identities for path-scoped cache invalidation.
//!
//! A scope records each name lookup that a path resolution makes, as the device
//! and inode of the directory and the name that it reads. The scope also records
//! each symbolic link that the resolution follows and the final object.
//!
//! A host-mediated change binds or unbinds one name in one directory, changes
//! the listing of that directory, and can change the named object in place. A
//! cached query stays valid when its scope is independent of all three effects.
//!
//! Identities, and not spellings, make the comparison. Thus symbolic-link
//! aliases (`/tmp` and `/private/tmp`), case aliases, bind mounts, and hard
//! links all compare equal when they reach the same object. Names compare
//! without ASCII case, and a name with other bytes matches every name.
//!
//! A confined process or a recursive removal can change a whole subtree. Every
//! resolution that reads a name in the subtree root depends on that effect.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::{FileKind, Follow, Host, Metadata};

/// The maximum number of directory chains that the table keeps.
const MAX_DIRS: usize = 4096;
/// The maximum number of nested resolutions, which also stops link loops.
const MAX_DEPTH: u8 = 40;

/// The device and inode of a filesystem object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    /// Return the identity of an object, or `None` if the host gives no inode.
    pub(super) fn of(metadata: &Metadata) -> Option<Self> {
        (metadata.ino != 0).then_some(Self {
            dev: metadata.dev,
            ino: metadata.ino,
        })
    }
}

/// One name lookup in one directory.
#[derive(Clone, Debug)]
pub(super) struct Lookup {
    dir: Identity,
    name: Box<[u8]>,
}

impl Lookup {
    /// Return `true` if a change to `other` can change this lookup.
    fn overlaps(&self, other: &Self) -> bool {
        self.dir == other.dir
            && (!self.name.is_ascii()
                || !other.name.is_ascii()
                || self.name.eq_ignore_ascii_case(&other.name))
    }
}

/// The resolution of one directory.
struct DirInfo {
    /// The lookups of the last step, one for each followed link.
    lookups: Vec<Lookup>,
    /// The links that the last step follows.
    links: Vec<Identity>,
    /// The resolutions of the directories that hold those names. Directories
    /// share them, so that a deep tree keeps each step one time.
    parents: Vec<Arc<DirInfo>>,
    /// The directory.
    id: Identity,
}

impl DirInfo {
    fn depends_on(&self, affected: &Affected) -> bool {
        self.lookups
            .iter()
            .any(|lookup| affected.changes_lookup(lookup))
            || self
                .links
                .iter()
                .chain([&self.id])
                .any(|identity| affected.changes_object(*identity))
            || self.parents.iter().any(|dir| dir.depends_on(affected))
    }

    /// Add every directory and link that the resolution goes through.
    fn add_identities(&self, into: &mut Vec<Identity>) {
        into.extend(self.lookups.iter().map(|lookup| lookup.dir));
        into.extend(&self.links);
        into.push(self.id);
        for dir in &self.parents {
            dir.add_identities(into);
        }
    }
}

/// The objects that the resolution of one path depends on.
#[derive(Default)]
pub(super) struct Scope {
    /// The resolutions of the directories that hold looked-up names.
    dirs: Vec<Arc<DirInfo>>,
    /// The final lookups, one for the path and one for each followed link.
    lookups: Vec<Lookup>,
    /// Symbolic links that the resolution follows.
    links: Vec<Identity>,
    /// The final object, if it exists.
    object: Option<(Identity, FileKind)>,
}

impl Scope {
    /// Estimate the heap that the scope uses on its own. Directory resolutions
    /// are shared, so each counts as one pointer.
    pub(super) fn heap_bytes(&self) -> usize {
        let lookups = self.lookups.iter().fold(0_usize, |bytes, lookup| {
            bytes
                .saturating_add(size_of::<Lookup>())
                .saturating_add(lookup.name.len().next_multiple_of(16))
        });
        lookups
            .saturating_add(self.dirs.len().saturating_mul(size_of::<Arc<DirInfo>>()))
            .saturating_add(self.links.len().saturating_mul(size_of::<Identity>()))
    }

    /// Return `true` if a change in `affected` can change this resolution.
    fn depends_on(&self, affected: &Affected) -> bool {
        self.path_depends_on(affected)
            || self
                .object
                .is_some_and(|(identity, _)| affected.listings.contains(&identity))
    }

    /// Return `true` if a change can change where the path leads, or the object
    /// itself. A change to the names in the final directory does not count.
    pub(super) fn path_depends_on(&self, affected: &Affected) -> bool {
        self.dirs.iter().any(|dir| dir.depends_on(affected))
            || self
                .lookups
                .iter()
                .any(|lookup| affected.changes_lookup(lookup))
            || self
                .links
                .iter()
                .copied()
                .chain(self.object.map(|(identity, _)| identity))
                .any(|identity| affected.changes_object(identity))
    }

    /// Return every identity that `path_depends_on` and `changed_listing`
    /// compare with a change, sorted and without repeats.
    ///
    /// A change can affect the scope only if one of these identities is in
    /// `Affected::keys`, so an index by these identities finds every affected
    /// scope.
    pub(super) fn identities(&self) -> Vec<Identity> {
        let mut ids = Vec::new();
        for dir in &self.dirs {
            dir.add_identities(&mut ids);
        }
        ids.extend(self.lookups.iter().map(|lookup| lookup.dir));
        ids.extend(&self.links);
        ids.extend(self.object.map(|(identity, _)| identity));
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Return the final object if the change can change the names in it.
    pub(super) fn changed_listing(&self, affected: &Affected) -> Option<Identity> {
        self.object
            .map(|(identity, _)| identity)
            .filter(|identity| affected.listings.contains(identity))
    }

    /// Return the effects of a change to the named object.
    fn affected(&self) -> Affected {
        Affected {
            names: self.lookups.clone(),
            listings: self.lookups.iter().map(|lookup| lookup.dir).collect(),
            changed: self
                .links
                .iter()
                .copied()
                .chain(self.object.map(|(identity, _)| identity))
                .collect(),
            // Every directory above the changed names, under every spelling:
            // the holding directories, their full resolutions, and the links.
            within: {
                let mut within = Vec::new();
                for dir in &self.dirs {
                    dir.add_identities(&mut within);
                }
                within.extend(self.lookups.iter().map(|lookup| lookup.dir));
                within.extend(self.object.map(|(identity, _)| identity));
                within
            },
            trees: Vec::new(),
        }
    }
}

/// The possible effects of one change.
#[derive(Default)]
pub(super) struct Affected {
    /// Names that the change can bind, unbind, or bind again.
    names: Vec<Lookup>,
    /// Directories whose entries and times the change can change.
    listings: Vec<Identity>,
    /// Objects that the change can change in place.
    changed: Vec<Identity>,
    /// Every directory that holds a changed name, at any depth.
    within: Vec<Identity>,
    /// Directories whose subtrees the change can change at any depth.
    trees: Vec<Identity>,
}

impl Affected {
    /// Combine the effects of several changed paths.
    pub(super) fn merge(parts: Vec<Self>) -> Self {
        parts.into_iter().fold(Self::default(), |mut all, part| {
            all.names.extend(part.names);
            all.listings.extend(part.listings);
            all.changed.extend(part.changed);
            all.within.extend(part.within);
            all.trees.extend(part.trees);
            all
        })
    }

    /// Return `true` if the change can change the result of `lookup`.
    fn changes_lookup(&self, lookup: &Lookup) -> bool {
        self.changed.contains(&lookup.dir)
            || self.trees.contains(&lookup.dir)
            || self.names.iter().any(|name| name.overlaps(lookup))
    }

    /// Return `true` if the change can change the object in place.
    fn changes_object(&self, identity: Identity) -> bool {
        self.changed.contains(&identity) || self.trees.contains(&identity)
    }

    /// Return `true` if the change can change the entry `name` of the directory `dir`.
    pub(super) fn changes_name(&self, dir: Identity, name: &[u8]) -> bool {
        let lookup = Lookup {
            dir,
            name: name.into(),
        };
        self.names.iter().any(|changed| changed.overlaps(&lookup))
    }

    /// Return the objects that the change can change, and the directories whose
    /// entries it can change.
    pub(super) fn objects(&self) -> impl Iterator<Item = Identity> + '_ {
        self.changed.iter().chain(&self.listings).copied()
    }

    /// Return every identity that the change compares with a scope: the
    /// changed objects, the subtree roots, the directories of the changed
    /// names, and the changed listings. A scope with none of these identities
    /// does not depend on the change.
    pub(super) fn keys(&self) -> impl Iterator<Item = Identity> + '_ {
        self.changed
            .iter()
            .chain(&self.trees)
            .chain(&self.listings)
            .copied()
            .chain(self.names.iter().map(|name| name.dir))
    }

    /// Return `true` if the change can change a whole subtree.
    pub(super) fn has_trees(&self) -> bool {
        !self.trees.is_empty()
    }
}

/// The lazy state of the scope of one cached record.
#[derive(Default)]
pub(super) enum ScopeState {
    /// The scope is not calculated yet.
    #[default]
    Pending,
    /// The scope is known.
    Known(Scope),
    /// The scope is not available. Every change removes the record.
    Unknown,
}

impl ScopeState {
    /// Calculate a pending scope, then return `true` if the record stays valid.
    ///
    /// With `tree`, the record also depends on every name below the path.
    pub(super) fn survives<H: Host + ?Sized>(
        &mut self,
        dirs: &mut Dirs,
        base: &H,
        path: &Path,
        affected: &Affected,
        tree: bool,
    ) -> bool {
        if matches!(self, Self::Pending) {
            *self = dirs
                .resolve(base, path, 0)
                .map_or(Self::Unknown, Self::Known);
        }
        match self {
            Self::Known(scope) => {
                !scope.depends_on(affected)
                    && !(tree
                        && scope
                            .object
                            .is_some_and(|(identity, _)| affected.within.contains(&identity)))
            }
            Self::Pending | Self::Unknown => false,
        }
    }
}

/// Directory resolutions, keyed by exact spelling.
#[derive(Default)]
pub(super) struct Dirs {
    chains: BTreeMap<OsString, Arc<DirInfo>>,
}

impl Dirs {
    /// Remove every resolution.
    pub(super) fn clear(&mut self) {
        self.chains.clear();
    }

    /// Return the effects of any change below `root`, including its removal.
    ///
    /// Trailing separators and `.` components do not change the subtree, so the
    /// root loses them first. For example, `/var/folders/x/T/` gives the effects
    /// of `/var/folders/x/T`. Return `None` if the effects are not certain.
    pub(super) fn affected_tree<H: Host + ?Sized>(
        &mut self,
        base: &H,
        root: &Path,
    ) -> Option<Affected> {
        let root: PathBuf = root.components().collect();
        let root = root.as_path();
        let mut affected = self.affected(base, root)?;
        match base.metadata(root, Follow::Yes) {
            Ok(metadata) if metadata.kind == FileKind::Dir => {
                affected.trees.push(Identity::of(&metadata)?);
            }
            Ok(metadata) => affected.changed.push(Identity::of(&metadata)?),
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        Some(affected)
    }

    /// Remove the resolutions that a change in `affected` can change.
    pub(super) fn retain_unaffected(&mut self, affected: &Affected) {
        self.chains.retain(|_, dir| !dir.depends_on(affected));
    }

    /// Return the effects of a change to `path`, before the change.
    ///
    /// Return `None` if the effects are not certain.
    pub(super) fn affected<H: Host + ?Sized>(&mut self, base: &H, path: &Path) -> Option<Affected> {
        self.locate(base, path).map(|scope| scope.affected())
    }

    /// Resolve `path`, or its highest missing ancestor if its directory is missing.
    pub(super) fn locate<H: Host + ?Sized>(&mut self, base: &H, path: &Path) -> Option<Scope> {
        if !plain(base, path) {
            return None;
        }
        let mut current = path;
        loop {
            if let Some(scope) = self.resolve(base, current, 0) {
                return Some(scope);
            }
            // A change can create missing parent directories. Then the highest
            // missing ancestor is the first new name.
            match base.metadata(current, Follow::No) {
                Err(error) if error.kind == ErrorKind::NotFound => current = current.parent()?,
                _ => return None,
            }
        }
    }

    /// Resolve `path` and return the objects that its resolution depends on.
    pub(super) fn resolve<H: Host + ?Sized>(
        &mut self,
        base: &H,
        path: &Path,
        depth: u8,
    ) -> Option<Scope> {
        if depth > MAX_DEPTH || !plain(base, path) {
            return None;
        }
        let Some(parent) = path.parent() else {
            let metadata = base.metadata(path, Follow::Yes).ok()?;
            return Some(Scope {
                object: Some((Identity::of(&metadata)?, metadata.kind)),
                ..Scope::default()
            });
        };
        let dir = self.dir(base, parent, depth + 1)?;
        let lookup = Lookup {
            dir: dir.id,
            name: path.file_name()?.as_encoded_bytes().into(),
        };
        match base.metadata(path, Follow::No) {
            Err(error) if error.kind == ErrorKind::NotFound => Some(Scope {
                dirs: vec![dir],
                lookups: vec![lookup],
                ..Scope::default()
            }),
            Err(_) => None,
            Ok(link) if link.kind == FileKind::Symlink => {
                let target = base.read_link(path).ok()?;
                let target = link_target(base, parent, &target)?;
                let mut scope = self.resolve(base, &target, depth + 1)?;
                scope.dirs.push(dir);
                scope.lookups.push(lookup);
                scope.links.push(Identity::of(&link)?);
                Some(scope)
            }
            Ok(metadata) => Some(Scope {
                dirs: vec![dir],
                lookups: vec![lookup],
                links: Vec::new(),
                object: Some((Identity::of(&metadata)?, metadata.kind)),
            }),
        }
    }

    /// Return the resolution of a directory.
    fn dir<H: Host + ?Sized>(&mut self, base: &H, path: &Path, depth: u8) -> Option<Arc<DirInfo>> {
        if let Some(dir) = self.chains.get(path.as_os_str()) {
            return Some(Arc::clone(dir));
        }
        if self.chains.len() >= MAX_DIRS {
            return None;
        }
        let scope = self.resolve(base, path, depth)?;
        let (id, FileKind::Dir) = scope.object? else {
            return None;
        };
        let dir = Arc::new(DirInfo {
            lookups: scope.lookups,
            links: scope.links,
            parents: scope.dirs,
            id,
        });
        self.chains
            .insert(path.as_os_str().to_owned(), Arc::clone(&dir));
        Some(dir)
    }
}

/// Check for a full path in the host's filesystem.
pub(super) fn is_absolute<H: Host + ?Sized>(base: &H, path: &Path) -> bool {
    path.is_absolute()
        || (cfg!(windows) && path.has_root() && {
            let cwd = base.initial_cwd();
            cwd.has_root() && !cwd.is_absolute()
        })
}

/// Return `true` for an absolute path in normal form.
///
/// A dot component, a repeated separator, or a trailing separator gives `false`.
pub(super) fn plain<H: Host + ?Sized>(base: &H, path: &Path) -> bool {
    is_absolute(base, path)
        && path.as_os_str().len() <= 4096
        && path.components().all(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
        && {
            let rebuilt = path.components().collect::<PathBuf>();
            let expected = rebuilt.as_os_str().as_encoded_bytes();
            let actual = path.as_os_str().as_encoded_bytes();
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(&a, &b)| a == b || (cfg!(windows) && a == b'/' && b == b'\\'))
        }
}

/// Return the path of a link target. Reject a target with dot components.
fn link_target<H: Host + ?Sized>(base: &H, parent: &Path, target: &Path) -> Option<PathBuf> {
    let path = if is_absolute(base, target) {
        target.to_path_buf()
    } else {
        if target
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return None;
        }
        parent.join(target)
    };
    plain(base, &path).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_normal_absolute_spellings() {
        // Use an absolute root for the platform.
        let base = crate::PureHost::default();
        let root = if cfg!(windows) { "C:\\work" } else { "/work" };
        let sep = std::path::MAIN_SEPARATOR;
        let path = |rest: &str| PathBuf::from(format!("{root}{rest}"));
        for spelling in [path(""), path(&format!("{sep}file"))] {
            assert!(plain(&base, &spelling), "{}", spelling.display());
        }
        for spelling in [
            PathBuf::from("work"),
            path(&format!("{sep}")),
            path(&format!("{sep}.{sep}file")),
            path(&format!("{sep}{sep}file")),
            path(&format!("{sep}..{sep}file")),
        ] {
            assert!(!plain(&base, &spelling), "{}", spelling.display());
        }
        let work = path("");
        assert_eq!(
            link_target(&base, &work, &Path::new("dir").join("file")),
            Some(work.join("dir").join("file"))
        );
        assert_eq!(
            link_target(&base, &work, &Path::new("..").join("file")),
            None
        );
        assert_eq!(
            link_target(&base, &work, &Path::new(".").join("file")),
            None
        );
        assert_eq!(
            link_target(&base, &work, &path(&format!("{sep}a{sep}..{sep}b"))),
            None
        );
    }
}
