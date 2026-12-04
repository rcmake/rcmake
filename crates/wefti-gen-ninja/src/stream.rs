//! Manifest writes with bounded memory.
//!
//! A large project gives a large `build.ninja` (about 40 MB for LLVM). The generator
//! does not keep the full text in memory. It sends each full buffer to a writer
//! thread, which appends the buffer to a temporary file next to the manifest. At the
//! end, the temporary file replaces the manifest with one rename. CMake also writes
//! the manifest to a temporary file and renames it.

use std::path::Path;

use wefti_base::hash::Sha256Hasher;
use wefti_gen_common::GenError;
use wefti_host::Host;

use crate::syntax::Ninja;

/// The number of bytes that a streaming manifest buffer holds before it sends them
/// to the writer thread.
pub(crate) const SPILL_BYTES: usize = 1 << 20;

/// The number of full buffers that can wait for the writer thread.
#[cfg(not(target_arch = "wasm32"))]
const QUEUE_DEPTH: usize = 2;

/// The sending side of a streaming manifest.
pub(crate) struct Spill {
    #[cfg(not(target_arch = "wasm32"))]
    sender: std::sync::mpsc::SyncSender<Vec<u8>>,
    /// Written buffers that the writer gives back for reuse. Reuse keeps the
    /// allocator from keeping each freed buffer in memory.
    #[cfg(not(target_arch = "wasm32"))]
    recycled: std::sync::mpsc::Receiver<Vec<u8>>,
    threshold: usize,
    lost: bool,
}

// A wasm32 host cannot start a writer thread, so it never streams.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl Spill {
    /// Return the buffer size that starts a send.
    pub(crate) fn threshold(&self) -> usize {
        self.threshold
    }

    /// Return `true` if a send failed.
    pub(crate) fn lost(&self) -> bool {
        self.lost
    }

    /// Return an empty buffer: a written buffer when one is back, or a new buffer
    /// with `capacity` bytes.
    pub(crate) fn empty_buffer(&self, capacity: usize) -> Vec<u8> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Ok(mut buffer) = self.recycled.try_recv() {
            buffer.clear();
            return buffer;
        }
        Vec::with_capacity(capacity)
    }

    /// Send `chunk` to the writer. A failed send marks the stream as incomplete.
    pub(crate) fn send(&mut self, chunk: Vec<u8>) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.sender.send(chunk).is_err() {
            self.lost = true;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = chunk;
            self.lost = true;
        }
    }
}

/// Write the manifest that `render` produces to `target`, and return the value that
/// `render` returns.
///
/// The bytes are the same as the bytes of an in-memory render. `target` changes only
/// when `render` succeeds. `capacity` is the start capacity of the in-memory buffer
/// when the host cannot stream.
///
/// # Errors
///
/// Returns the error of `render`, or an error if the host cannot write or rename the
/// file.
pub(crate) fn write_manifest<T>(
    host: &dyn Host,
    target: &Path,
    capacity: usize,
    render: impl FnOnce(&mut Ninja) -> Result<T, GenError>,
) -> Result<T, GenError> {
    write_manifest_with(host, target, capacity, spill_threshold(), render)
}

/// The size and SHA-256 digest of a manifest produced by this writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ManifestDigest {
    pub(crate) len: u64,
    pub(crate) sha256: [u8; 32],
}

#[derive(Default)]
struct ManifestHasher {
    len: u64,
    hash: Sha256Hasher,
}

impl ManifestHasher {
    fn update(&mut self, bytes: &[u8]) {
        self.len += bytes.len() as u64;
        self.hash.update(bytes);
    }

    fn finish(self) -> ManifestDigest {
        ManifestDigest {
            len: self.len,
            sha256: self.hash.finalize_bytes(),
        }
    }
}

pub(crate) fn write_manifest_hashed<T>(
    host: &dyn Host,
    target: &Path,
    capacity: usize,
    hash: bool,
    render: impl FnOnce(&mut Ninja) -> Result<T, GenError>,
) -> Result<(T, Option<ManifestDigest>), GenError> {
    write_manifest_inner(host, target, capacity, spill_threshold(), hash, render)
}

#[cfg(test)]
thread_local! {
    /// The spill threshold of [`write_manifest`] on this thread, for tests.
    pub(crate) static TEST_SPILL_BYTES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(SPILL_BYTES) };
}

#[cfg(test)]
fn spill_threshold() -> usize {
    TEST_SPILL_BYTES.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn spill_threshold() -> usize {
    SPILL_BYTES
}

/// [`write_manifest`] with a set spill threshold.
pub(crate) fn write_manifest_with<T>(
    host: &dyn Host,
    target: &Path,
    capacity: usize,
    threshold: usize,
    render: impl FnOnce(&mut Ninja) -> Result<T, GenError>,
) -> Result<T, GenError> {
    write_manifest_inner(host, target, capacity, threshold, false, render).map(|(value, _)| value)
}

fn write_manifest_inner<T>(
    host: &dyn Host,
    target: &Path,
    capacity: usize,
    threshold: usize,
    hash: bool,
    render: impl FnOnce(&mut Ninja) -> Result<T, GenError>,
) -> Result<(T, Option<ManifestDigest>), GenError> {
    #[cfg(not(target_arch = "wasm32"))]
    match streamed(host, target, threshold, hash, render) {
        Ok(result) => result,
        Err(render) => buffered(host, target, capacity, hash, render),
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = threshold;
        buffered(host, target, capacity, hash, render)
    }
}

fn buffered<T>(
    host: &dyn Host,
    target: &Path,
    capacity: usize,
    hash: bool,
    render: impl FnOnce(&mut Ninja) -> Result<T, GenError>,
) -> Result<(T, Option<ManifestDigest>), GenError> {
    let mut ninja = Ninja::from_bytes(Vec::with_capacity(capacity));
    let value = render(&mut ninja)?;
    crate::write_always(host, target, &ninja.0)?;
    let digest = hash.then(|| {
        let mut hasher = ManifestHasher::default();
        hasher.update(&ninja.0);
        hasher.finish()
    });
    Ok((value, digest))
}

/// Render on this thread and write on a writer thread. Return `render` unused when
/// the writer thread cannot start.
#[cfg(not(target_arch = "wasm32"))]
fn streamed<T, R>(
    host: &dyn Host,
    target: &Path,
    threshold: usize,
    hash: bool,
    render: R,
) -> Result<Result<(T, Option<ManifestDigest>), GenError>, R>
where
    R: FnOnce(&mut Ninja) -> Result<T, GenError>,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<u8>>(QUEUE_DEPTH);
    let (giver, recycled) = std::sync::mpsc::channel::<Vec<u8>>();
    let outcome = std::thread::scope(|scope| {
        let writer = std::thread::Builder::new()
            .name("wefti-ninja-writer".into())
            .spawn_scoped(scope, move || {
                let mut hasher = hash.then(ManifestHasher::default);
                let mut temp = None;
                let mut written = Ok(());
                // Read every chunk, also after an error, so that a send never blocks.
                for chunk in receiver {
                    if written.is_ok() {
                        if let Some(hasher) = &mut hasher {
                            hasher.update(&chunk);
                        }
                        written = match &temp {
                            Some(file) => TempFile::append(file, &chunk),
                            None => {
                                TempFile::create(host, target, &chunk).map(|file| temp = Some(file))
                            }
                        };
                    }
                    let _ = giver.send(chunk);
                }
                // On error, the drop of `temp` removes the file.
                written.map(|()| (temp, hasher.map(ManifestHasher::finish)))
            });
        let Ok(writer) = writer else {
            return Err(render);
        };
        let mut ninja = Ninja::streaming(Spill {
            sender,
            recycled,
            threshold,
            lost: false,
        });
        let rendered = render(&mut ninja);
        // A failed render sends no more text. The drop of `ninja` closes the stream.
        let lost = if rendered.is_ok() {
            ninja.finish_stream()
        } else {
            drop(ninja);
            false
        };
        let written = writer
            .join()
            .unwrap_or_else(|_| Err(wefti_host::HostError::unsupported("The writer stopped.")));
        Ok((rendered, written, lost))
    });
    let (rendered, written, lost) = outcome?;
    Ok(commit(host, target, rendered, written, lost))
}

/// Replace `target` with the temporary file of a finished stream. Each error return
/// drops the temporary file, which removes it.
#[cfg(not(target_arch = "wasm32"))]
fn commit<T>(
    host: &dyn Host,
    target: &Path,
    rendered: Result<T, GenError>,
    written: wefti_host::HostResult<(Option<TempFile<'_>>, Option<ManifestDigest>)>,
    lost: bool,
) -> Result<(T, Option<ManifestDigest>), GenError> {
    let failure = |message: String| GenError::Write {
        path: wefti_host::path::from_native(target),
        message: message.into(),
    };
    let value = rendered?;
    let (temp, digest) = written.map_err(|error| failure(error.to_string()))?;
    if lost {
        return Err(failure("The manifest stream is incomplete.".into()));
    }
    // An empty manifest sends no chunk, so the writer made no file.
    let temp = match temp {
        Some(temp) => temp,
        None => TempFile::create(host, target, b"").map_err(|error| failure(error.to_string()))?,
    };
    temp.rename_to(target)
        .map(|()| (value, digest))
        .map_err(|error| failure(error.to_string()))
}

/// The number of names that [`TempFile::create`] tries before it stops.
#[cfg(not(target_arch = "wasm32"))]
const TEMP_ATTEMPTS: u32 = 32;

/// The sequence number of the next temporary file name in this process.
#[cfg(not(target_arch = "wasm32"))]
static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A temporary file in the directory of its target, so that the rename does not cross
/// a file system. A drop removes the file, also during a panic, unless
/// [`TempFile::rename_to`] moved it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct TempFile<'h> {
    host: &'h dyn Host,
    path: std::path::PathBuf,
    armed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'h> TempFile<'h> {
    /// Create a new file `.<name>.<pid>-<seq>.tmp` next to `target` with `bytes`.
    ///
    /// The file must not exist, so a link or a file of a different writer is never
    /// written. When a name is in use, the next sequence number is tried.
    pub(crate) fn create(
        host: &'h dyn Host,
        target: &Path,
        bytes: &[u8],
    ) -> wefti_host::HostResult<Self> {
        use std::sync::atomic::Ordering;

        let name = target.file_name().unwrap_or_default();
        let pid = host.system().pid;
        let mut last = None;
        for _ in 0..TEMP_ATTEMPTS {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut file = std::ffi::OsString::from(".");
            file.push(name);
            file.push(format!(".{pid}-{sequence}.tmp"));
            let path = target.with_file_name(file);
            match host.write(&path, bytes, wefti_host::WriteMode::CreateNew) {
                Ok(()) => {
                    return Ok(Self {
                        host,
                        path,
                        armed: true,
                    });
                }
                Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => {
                    last = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| {
            wefti_host::HostError::unsupported("No temporary file name is free.")
        }))
    }

    /// Append `bytes` to the file. A link at the path is not followed.
    pub(crate) fn append(&self, bytes: &[u8]) -> wefti_host::HostResult<()> {
        self.host
            .write(&self.path, bytes, wefti_host::WriteMode::AppendRegular)
    }

    /// Replace `target` with the file.
    pub(crate) fn rename_to(mut self, target: &Path) -> wefti_host::HostResult<()> {
        self.host.rename(&self.path, target)?;
        self.armed = false;
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.host.remove_file(&self.path);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::path::Path;

    use wefti_base::BString;
    use wefti_host::{Host, PureHost, ReadRange};

    use super::write_manifest_with;
    use crate::syntax::Ninja;

    /// Assert that no temporary file stays in `dir`.
    fn assert_no_temp_files(host: &PureHost, dir: &Path) {
        let entries = host.read_dir(dir).unwrap_or_default();
        let temps: Vec<_> = entries
            .iter()
            .filter(|entry| entry.name.ends_with(b".tmp"))
            .map(|entry| entry.name.clone())
            .collect();
        assert!(temps.is_empty(), "temporary files stay: {temps:?}");
    }

    fn render_edges(ninja: &mut Ninja, count: usize) {
        for index in 0..count {
            let output = BString::from(format!("obj/file_{index}.o"));
            ninja.phony(&output, &[]);
            ninja.spill();
        }
    }

    #[test]
    fn streamed_manifest_matches_in_memory_render() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let dir = Path::new("/work/build");
        host.create_dir_all(dir)?;
        let mut reference = Ninja::default();
        render_edges(&mut reference, 500);
        for threshold in [1, 7, 64, 4096, 1 << 20] {
            let target = dir.join(format!("build-{threshold}.ninja"));
            write_manifest_with(&host, &target, 0, threshold, |ninja| {
                render_edges(ninja, 500);
                Ok(())
            })?;
            let written = host.read(&target, ReadRange::All { limit: 1 << 24 })?;
            assert_eq!(written, reference.0, "threshold {threshold}");
            assert_no_temp_files(&host, dir);
        }
        Ok(())
    }

    #[test]
    fn streamed_manifest_writes_an_empty_file() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let target = Path::new("/work/build/build.ninja");
        host.create_dir_all(Path::new("/work/build"))?;
        host.write(target, b"old", wefti_host::WriteMode::Truncate)?;
        write_manifest_with(&host, target, 0, 1, |_| Ok(()))?;
        assert!(host.read(target, ReadRange::All { limit: 16 })?.is_empty());
        Ok(())
    }

    #[test]
    fn failed_render_keeps_the_old_manifest() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let target = Path::new("/work/build/build.ninja");
        host.create_dir_all(Path::new("/work/build"))?;
        host.write(target, b"old", wefti_host::WriteMode::Truncate)?;
        let result = write_manifest_with(&host, target, 0, 1, |ninja| {
            render_edges(ninja, 100);
            Err::<(), _>(wefti_gen_common::GenError::Invalid("stop".into()))
        });
        assert!(result.is_err());
        assert_eq!(host.read(target, ReadRange::All { limit: 16 })?, b"old");
        assert_no_temp_files(&host, Path::new("/work/build"));
        Ok(())
    }

    #[test]
    fn failed_empty_render_keeps_the_old_manifest() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let target = Path::new("/work/build/build.ninja");
        host.create_dir_all(Path::new("/work/build"))?;
        host.write(target, b"old", wefti_host::WriteMode::Truncate)?;
        let result = write_manifest_with(&host, target, 0, 1, |_| {
            Err::<(), _>(wefti_gen_common::GenError::Invalid("stop".into()))
        });
        assert!(result.is_err());
        assert_eq!(host.read(target, ReadRange::All { limit: 16 })?, b"old");
        assert_no_temp_files(&host, Path::new("/work/build"));
        Ok(())
    }

    #[test]
    fn a_link_at_a_temporary_name_is_not_followed() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let dir = Path::new("/work/build");
        host.create_dir_all(dir)?;
        let victim = Path::new("/work/victim");
        host.write(victim, b"keep", wefti_host::WriteMode::Truncate)?;
        let pid = host.system().pid;
        let next = super::TEMP_SEQUENCE.load(std::sync::atomic::Ordering::Relaxed);
        for sequence in next..next + 4 {
            host.symlink(
                victim,
                &dir.join(format!(".build.ninja.{pid}-{sequence}.tmp")),
            )?;
        }
        let target = dir.join("build.ninja");
        write_manifest_with(&host, &target, 0, 1, |ninja| {
            render_edges(ninja, 10);
            Ok(())
        })?;
        assert_eq!(host.read(victim, ReadRange::All { limit: 16 })?, b"keep");
        let mut reference = Ninja::default();
        render_edges(&mut reference, 10);
        assert_eq!(
            host.read(&target, ReadRange::All { limit: 1 << 16 })?,
            reference.0
        );
        Ok(())
    }
}
