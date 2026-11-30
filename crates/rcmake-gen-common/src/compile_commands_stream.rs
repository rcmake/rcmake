//! Write `compile_commands.json` with bounded memory.
//!
//! The database of a large project is several megabytes. The writer compares each
//! rendered chunk with the same bytes of the old file. While the bytes agree, it
//! writes nothing. At the first difference, it copies the agreed prefix of the old
//! file to a temporary file and continues there. At the end, the temporary file
//! replaces the old file with one rename. An unchanged database keeps its file and
//! its modification time.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rcmake_base::BString;
use rcmake_host::{Host, HostError, HostResult, ReadSeek, WriteMode, path::from_native};
use rcmake_model::{GeneratorKind, TargetId};
use rcmake_resolve::{BuildGraph, GenerationResult};

use super::render_selected_into;
use crate::GenError;

/// The number of rendered bytes that the writer collects before it compares or
/// writes them.
pub(super) const CHUNK_BYTES: usize = 64 * 1024;

/// Write the compile database of the selected targets to `path`, as
/// [`render_selected`](super::render_selected) renders it.
///
/// The file changes only when its bytes change. The writer keeps about 64 KiB of the
/// database in memory, not the full text.
///
/// # Errors
///
/// Returns a render error, or an error if the host cannot read, write, or rename a
/// file. On error, the old file stays.
pub fn write_selected(
    host: &dyn Host,
    path: &Path,
    result: &GenerationResult,
    graph: &BuildGraph,
    build_dir: &[u8],
    generator: GeneratorKind,
    selection: Option<&HashSet<TargetId>>,
) -> Result<(), GenError> {
    write_chunked(host, path, CHUNK_BYTES, |flush| {
        render_selected_into(result, graph, build_dir, generator, selection, flush)
    })
}

/// Render through `render` and write the text to `path` when it differs from the
/// file. `render` gets a flush callback and returns the text that it did not flush.
pub(super) fn write_chunked(
    host: &dyn Host,
    path: &Path,
    chunk_bytes: usize,
    render: impl FnOnce(&mut super::Flush<'_>) -> Result<BString, GenError>,
) -> Result<(), GenError> {
    let mut writer = ChangedWriter::new(host, path);
    let rest = render(&mut |buffer: &mut BString| {
        if buffer.len() >= chunk_bytes {
            let pushed = writer.push(buffer);
            buffer.clear();
            return pushed;
        }
        Ok(())
    })?;
    writer.push(&rest)?;
    // On error, the drop of `writer` removes the temporary file.
    writer.finish()
}

/// The number of names that [`TempFile::create`] tries before it stops.
const TEMP_ATTEMPTS: u32 = 32;

/// The sequence number of the next temporary file name in this process.
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A temporary file in the directory of its target, so that the rename does not cross
/// a file system. A drop removes the file, also during a panic, unless
/// [`TempFile::rename_to`] moved it.
struct TempFile<'h> {
    host: &'h dyn Host,
    path: PathBuf,
    armed: bool,
}

impl<'h> TempFile<'h> {
    /// Create a new file `.<name>.<pid>-<seq>.tmp` next to `target` with `bytes`.
    ///
    /// The file must not exist, so a link or a file of a different writer is never
    /// written. When a name is in use, the next sequence number is tried.
    fn create(host: &'h dyn Host, target: &Path, bytes: &[u8]) -> HostResult<Self> {
        let name = target.file_name().unwrap_or_default();
        let pid = host.system().pid;
        let mut last = None;
        for _ in 0..TEMP_ATTEMPTS {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut file = OsString::from(".");
            file.push(name);
            file.push(format!(".{pid}-{sequence}.tmp"));
            let path = target.with_file_name(file);
            match host.write(&path, bytes, WriteMode::CreateNew) {
                Ok(()) => {
                    return Ok(Self {
                        host,
                        path,
                        armed: true,
                    });
                }
                Err(error) if error.kind == ErrorKind::AlreadyExists => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| HostError::unsupported("No temporary file name is free.")))
    }

    /// Append `bytes` to the file. A link at the path is not followed.
    fn append(&self, bytes: &[u8]) -> HostResult<()> {
        self.host.write(&self.path, bytes, WriteMode::AppendRegular)
    }

    /// Replace `target` with the file.
    fn rename_to(mut self, target: &Path) -> HostResult<()> {
        self.host.rename(&self.path, target)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.host.remove_file(&self.path);
        }
    }
}

/// Read into `buffer` and try again when a signal interrupts the read.
fn read_retry(reader: &mut dyn Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

enum State {
    /// The rendered bytes agree with the first `offset` bytes of the old file.
    Same { offset: u64 },
    /// The bytes differ. The temporary file holds all bytes up to now.
    Changed,
}

struct ChangedWriter<'h> {
    host: &'h dyn Host,
    path: &'h Path,
    /// The temporary file, after the first write.
    temp: Option<TempFile<'h>>,
    old: Option<Box<dyn ReadSeek + 'h>>,
    state: State,
    scratch: Vec<u8>,
}

impl<'h> ChangedWriter<'h> {
    fn new(host: &'h dyn Host, path: &'h Path) -> Self {
        let old = host.open_read(path).ok();
        let state = if old.is_some() {
            State::Same { offset: 0 }
        } else {
            State::Changed
        };
        Self {
            host,
            path,
            temp: None,
            old,
            state,
            scratch: Vec::new(),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), GenError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if let State::Same { offset } = self.state {
            if self.old_matches(bytes) {
                self.state = State::Same {
                    offset: offset.saturating_add(bytes.len() as u64),
                };
                return Ok(());
            }
            self.copy_old_prefix(offset)?;
        }
        self.append(bytes)
    }

    fn finish(mut self) -> Result<(), GenError> {
        if let State::Same { offset } = self.state {
            let mut probe = [0_u8; 1];
            let at_end = self
                .old
                .as_mut()
                .is_some_and(|old| matches!(read_retry(old, &mut probe), Ok(0)));
            if at_end {
                return Ok(());
            }
            // The old file is longer than the new text.
            self.copy_old_prefix(offset)?;
        }
        if self.temp.is_none() {
            self.append(b"")?;
        }
        self.old = None;
        let Some(temp) = self.temp.take() else {
            return Ok(());
        };
        temp.rename_to(self.path)
            .map_err(|error| write_error(self.path, &error))
    }

    /// Read `bytes.len()` bytes of the old file and compare them with `bytes`.
    fn old_matches(&mut self, bytes: &[u8]) -> bool {
        let Some(old) = self.old.as_mut() else {
            return false;
        };
        self.scratch.resize(bytes.len(), 0);
        let mut filled = 0;
        while filled < self.scratch.len() {
            match self
                .scratch
                .get_mut(filled..)
                .map(|rest| read_retry(old, rest))
            {
                Some(Ok(0) | Err(_)) | None => return false,
                Some(Ok(count)) => filled += count,
            }
        }
        self.scratch == bytes
    }

    /// Start the temporary file with the first `len` bytes of the old file.
    ///
    /// The copy reads the open handle of the old file again from the start. It does
    /// not open the path again, so a file that replaces the old file in between does
    /// not give the prefix.
    fn copy_old_prefix(&mut self, len: u64) -> Result<(), GenError> {
        self.state = State::Changed;
        let Some(mut old) = self.old.take() else {
            return Ok(());
        };
        if len == 0 {
            return Ok(());
        }
        let path = self.path;
        let io_error =
            |error: io::Error| write_error(path, &HostError::from_io(error, Some(path.into())));
        old.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut remaining = len;
        let mut buffer = vec![0_u8; CHUNK_BYTES];
        while remaining > 0 {
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let count = buffer
                .get_mut(..want)
                .map(|slice| read_retry(&mut old, slice))
                .transpose()
                .map_err(io_error)?
                .unwrap_or(0);
            if count == 0 {
                return Err(GenError::Write {
                    path: from_native(self.path),
                    message: "The file changed during the compile database write.".into(),
                });
            }
            self.append(buffer.get(..count).unwrap_or_default())?;
            remaining = remaining.saturating_sub(count as u64);
        }
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), GenError> {
        match &self.temp {
            Some(temp) => temp
                .append(bytes)
                .map_err(|error| write_error(&temp.path, &error)),
            None => {
                self.temp = Some(
                    TempFile::create(self.host, self.path, bytes)
                        .map_err(|error| write_error(self.path, &error))?,
                );
                Ok(())
            }
        }
    }
}

fn write_error(path: &Path, error: &HostError) -> GenError {
    GenError::Write {
        path: from_native(path),
        message: error.to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rcmake_base::BString;
    use rcmake_host::{FileTime, Follow, Host, PureHost, ReadRange, WriteMode};

    use super::write_chunked;
    use crate::GenError;

    const FILE: &str = "/out/compile_commands.json";

    /// Render `text` in pieces of `piece` bytes, as the database renderer does.
    fn render_pieces(
        text: &[u8],
        piece: usize,
    ) -> impl FnOnce(&mut super::super::Flush<'_>) -> Result<BString, GenError> + '_ {
        move |flush| {
            let mut buffer = BString::default();
            for part in text.chunks(piece.max(1)) {
                buffer.extend_from_slice(part);
                flush(&mut buffer)?;
            }
            Ok(buffer)
        }
    }

    fn read(host: &PureHost) -> Vec<u8> {
        host.read(Path::new(FILE), ReadRange::All { limit: 1 << 20 })
            .unwrap_or_default()
    }

    /// Assert that no temporary file stays in the output directory.
    fn assert_no_temp_files(host: &PureHost) {
        let entries = host.read_dir(Path::new("/out")).unwrap_or_default();
        let temps: Vec<_> = entries
            .iter()
            .filter(|entry| entry.name.ends_with(b".tmp"))
            .map(|entry| entry.name.clone())
            .collect();
        assert!(temps.is_empty(), "temporary files stay: {temps:?}");
    }

    fn mtime(host: &PureHost) -> Option<FileTime> {
        host.metadata(Path::new(FILE), Follow::Yes)
            .ok()
            .map(|metadata| metadata.mtime)
    }

    #[test]
    fn writes_new_changed_shorter_and_longer_files() -> Result<(), Box<dyn std::error::Error>> {
        let text: Vec<u8> = (0..5000_u32).flat_map(|n| n.to_le_bytes()).collect();
        for chunk in [1, 7, 100, 4096, 1 << 20] {
            for old in [
                None,
                Some(text.clone()),
                Some(text.get(..1234).unwrap_or_default().to_vec()),
                Some([text.as_slice(), b"tail"].concat()),
                Some({
                    let mut changed = text.clone();
                    if let Some(byte) = changed.get_mut(9000) {
                        *byte ^= 1;
                    }
                    changed
                }),
                Some(Vec::new()),
            ] {
                let host = PureHost::default();
                host.create_dir_all(Path::new("/out"))?;
                if let Some(old) = &old {
                    host.write(Path::new(FILE), old, WriteMode::Truncate)?;
                }
                write_chunked(&host, Path::new(FILE), chunk, render_pieces(&text, 333))?;
                assert!(
                    read(&host) == text,
                    "chunk {chunk}, old {:?}",
                    old.map(|o| o.len())
                );
                assert_no_temp_files(&host);
            }
        }
        Ok(())
    }

    #[test]
    fn unchanged_bytes_keep_the_file_time() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        host.create_dir_all(Path::new("/out"))?;
        let text = b"[\n{\n  \"file\": \"a.c\"\n}\n]\n".repeat(200);
        write_chunked(&host, Path::new(FILE), 64, render_pieces(&text, 50))?;
        let before = mtime(&host);
        host.sleep(std::time::Duration::from_secs(2));
        write_chunked(&host, Path::new(FILE), 64, render_pieces(&text, 50))?;
        assert_eq!(mtime(&host), before);
        let mut changed = text.clone();
        changed.extend_from_slice(b"\n");
        write_chunked(&host, Path::new(FILE), 64, render_pieces(&changed, 50))?;
        assert_ne!(mtime(&host), before);
        assert_eq!(read(&host), changed);
        Ok(())
    }

    #[test]
    fn a_render_error_keeps_the_old_file() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        host.create_dir_all(Path::new("/out"))?;
        host.write(Path::new(FILE), b"old", WriteMode::Truncate)?;
        let result = write_chunked(&host, Path::new(FILE), 1, |flush| {
            let mut buffer = BString::from("new text");
            flush(&mut buffer)?;
            Err(GenError::Invalid("stop".into()))
        });
        assert!(result.is_err());
        assert_eq!(read(&host), b"old");
        assert_no_temp_files(&host);
        Ok(())
    }
}
