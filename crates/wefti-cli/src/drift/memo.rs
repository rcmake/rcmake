//! Digests of tool files, reused while the file identity stays the same.
//!
//! A compiler can be larger than 100 MB, so each configure must not hash it
//! again. The memo saves its digests to `CMakeFiles/wefti/drift-digests-v1.json`.
//! A later process reuses a saved digest only if every identity field of the
//! file is the same. The file is a cache: a missing, damaged, or unwritable file
//! only makes wefti hash the tools again.
//!
//! A digest is saved only if the identity can show each later change:
//!
//! - The host gives an inode number and a change time. A program can restore the
//!   modification time of a changed file, but not the change time.
//! - The file did not change shortly before the digest. A second change in the
//!   same timestamp interval could keep the same identity.
//! - The identity is the same before and after the read.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_host::{FileTime, Follow, Host, path};
use wefti_json::{
    FieldError, FromJson, ToJson, Value, deny_unknown, object, parse, req, write_styled,
};
use wefti_store::Digest;

use super::{READ_OPTIONS, read_bounded};

/// Path of the saved digests relative to the build directory.
pub(super) const DIGESTS: &str = "CMakeFiles/wefti/drift-digests-v1.json";
const VERSION: u32 = 1;
/// Maximum size of the saved digest file.
pub(super) const DIGESTS_LIMIT: u64 = 32 * 1024;
/// Maximum number of saved digests.
pub(super) const ENTRY_LIMIT: usize = 256;
/// Minimum age of the last file change before a digest is saved. It is longer
/// than the timestamp interval of common filesystems.
const SETTLE_NANOS: i128 = 2_000_000_000;

/// File identity that decides whether a saved digest is still valid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    len: u64,
    mtime: FileTime,
    ctime: Option<FileTime>,
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    /// The identity of `file`, or `None` if the host cannot identify the object.
    fn of(host: &dyn Host, file: &Path) -> Option<Self> {
        let meta = host.metadata_fresh(file, Follow::Yes).ok()?;
        (meta.ino != 0).then_some(Self {
            len: meta.len,
            mtime: meta.mtime,
            ctime: meta.ctime,
            dev: meta.dev,
            ino: meta.ino,
        })
    }

    /// Return `true` if a later process can trust this identity.
    fn settled(&self, now: FileTime) -> bool {
        let nanos = |time: FileTime| i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos);
        self.ctime
            .is_some_and(|ctime| nanos(now) - nanos(self.mtime.max(ctime)) >= SETTLE_NANOS)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    identity: FileIdentity,
    digest: Digest,
    /// A later process can reuse the digest.
    durable: bool,
    /// This process asked for the digest. Other entries are not saved again.
    used: bool,
}

/// One saved digest.
struct Saved {
    path: BString,
    identity: FileIdentity,
    digest: Digest,
}

impl ToJson for Saved {
    fn to_json(&self) -> Value {
        let ctime = self.identity.ctime.unwrap_or_default();
        Value::object_from([
            ("path", self.path.to_json()),
            ("dev", self.identity.dev.to_json()),
            ("ino", self.identity.ino.to_json()),
            ("len", self.identity.len.to_json()),
            ("mtime_secs", self.identity.mtime.secs.to_json()),
            ("mtime_nanos", self.identity.mtime.nanos.to_json()),
            ("ctime_secs", ctime.secs.to_json()),
            ("ctime_nanos", ctime.nanos.to_json()),
            ("sha256", self.digest.to_json()),
        ])
    }
}

impl FromJson for Saved {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(
            obj,
            &[
                "path",
                "dev",
                "ino",
                "len",
                "mtime_secs",
                "mtime_nanos",
                "ctime_secs",
                "ctime_nanos",
                "sha256",
            ],
        )?;
        Ok(Self {
            path: req(obj, "path")?,
            identity: FileIdentity {
                dev: req(obj, "dev")?,
                ino: req(obj, "ino")?,
                len: req(obj, "len")?,
                mtime: FileTime {
                    secs: req(obj, "mtime_secs")?,
                    nanos: req(obj, "mtime_nanos")?,
                },
                ctime: Some(FileTime {
                    secs: req(obj, "ctime_secs")?,
                    nanos: req(obj, "ctime_nanos")?,
                }),
            },
            digest: req(obj, "sha256")?,
        })
    }
}

fn digests_path(bin: &Path) -> PathBuf {
    bin.join(path::to_native(DIGESTS.as_bytes()))
}

/// Read the saved digests. Any error gives no entries.
fn read_saved(host: &dyn Host, bin: &Path) -> Vec<Saved> {
    let entries = || {
        let bytes = read_bounded(host, &digests_path(bin), DIGESTS_LIMIT)?;
        let value = parse(&bytes, &READ_OPTIONS).ok()?;
        let obj = object(&value).ok()?;
        deny_unknown(obj, &["version", "files"]).ok()?;
        (req::<u32>(obj, "version").ok()? == VERSION)
            .then(|| req::<Vec<Saved>>(obj, "files").ok())?
    };
    let mut entries = entries().unwrap_or_default();
    entries.truncate(ENTRY_LIMIT);
    entries
}

/// Digests of tool files by path.
///
/// One configure uses one memo for its checks before and after generation, so a
/// tool is hashed at most once. [`Self::load`] and [`Self::save`] share the
/// digests with later configures of the same build directory.
#[derive(Default)]
pub(crate) struct DigestMemo(RefCell<BTreeMap<PathBuf, Slot>>);

impl DigestMemo {
    /// Start with the digests that an earlier configure of `bin` saved.
    pub(super) fn load(host: &dyn Host, bin: &Path) -> Self {
        let slots = read_saved(host, bin)
            .into_iter()
            .map(|saved| {
                let slot = Slot {
                    identity: saved.identity,
                    digest: saved.digest,
                    durable: true,
                    used: false,
                };
                (path::to_native(&saved.path), slot)
            })
            .collect();
        Self(RefCell::new(slots))
    }

    /// The SHA-256 digest of `file`, or `None` if the file cannot be read.
    pub(super) fn digest(&self, host: &dyn Host, file: &Path) -> Option<Digest> {
        let identity = FileIdentity::of(host, file);
        if let Some(identity) = identity
            && let Some(slot) = self.0.borrow_mut().get_mut(file)
            && slot.identity == identity
        {
            slot.used = true;
            return Some(slot.digest);
        }
        let now = host.now();
        let digest = wefti_store::file_digest(host, file).ok();
        match (identity, digest) {
            (Some(identity), Some(digest)) => {
                let durable =
                    identity.settled(now) && FileIdentity::of(host, file) == Some(identity);
                self.0.borrow_mut().insert(
                    file.to_owned(),
                    Slot {
                        identity,
                        digest,
                        durable,
                        used: true,
                    },
                );
            }
            _ => {
                self.0.borrow_mut().remove(file);
            }
        }
        digest
    }

    /// Save the digests that this process used. Do not write an unchanged file.
    ///
    /// The result is not reported, because a later configure can hash again.
    pub(super) fn save(&self, host: &dyn Host, bin: &Path) {
        let file = digests_path(bin);
        // Room for the version and the array syntax around the entries.
        let mut size = 64;
        let files: Vec<Value> = self
            .0
            .borrow()
            .iter()
            .filter(|(_, slot)| slot.used && slot.durable)
            .take(ENTRY_LIMIT)
            .map(|(name, slot)| {
                Saved {
                    path: path::from_native(name),
                    identity: slot.identity,
                    digest: slot.digest,
                }
                .to_json()
            })
            .take_while(|entry| {
                size += write_styled(entry, "").len() + 2;
                u64::try_from(size).is_ok_and(|size| size <= DIGESTS_LIMIT)
            })
            .collect();
        let previous = read_bounded(host, &file, DIGESTS_LIMIT);
        if files.is_empty() && previous.is_none() {
            return;
        }
        let value = Value::object_from([
            ("version", VERSION.to_json()),
            ("files", Value::Array(files)),
        ]);
        let mut bytes: Vec<u8> = write_styled(&value, "").into();
        bytes.push(b'\n');
        if previous.as_ref() == Some(&bytes) {
            return;
        }
        let _ = file
            .parent()
            .map_or(Ok(()), |dir| host.create_dir_all(dir))
            .and_then(|()| crate::probe_cache::replace_file(host, &file, &bytes));
    }
}

#[cfg(test)]
mod tests;
