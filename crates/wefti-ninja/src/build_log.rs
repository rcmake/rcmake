// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use wefti_host::{FileTime, Host, Stream, WriteMode};

use crate::{NinjaError, atomic_write, read_optional};

pub(crate) const MAX_LOG: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) mtime: i64,
    pub(crate) hash: u64,
}

#[derive(Debug)]
pub(crate) struct BuildLog {
    pub(crate) version: u8,
    pub(crate) entries: BTreeMap<String, Entry>,
    pub(crate) changed: bool,
    size: usize,
    total: usize,
}

impl Default for BuildLog {
    fn default() -> Self {
        Self {
            version: 7,
            entries: BTreeMap::new(),
            changed: false,
            size: 0,
            total: 0,
        }
    }
}

impl BuildLog {
    pub(crate) fn load(host: &dyn Host, dir: &Path) -> Result<Self, NinjaError> {
        let (bytes, reset) = read_log(host, &dir.join(".ninja_log"))?;
        let mut log = bytes.map_or_else(Self::default, |bytes| Self::parse(&bytes));
        log.changed |= reset;
        Ok(log)
    }

    fn parse(bytes: &[u8]) -> Self {
        let mut lines = bytes.split_inclusive(|&byte| byte == b'\n');
        let mut log = Self::default();
        log.version = match lines.next() {
            Some(b"# ninja log v5\n" | b"# ninja log v5\r\n") => 5,
            Some(b"# ninja log v6\n" | b"# ninja log v6\r\n") => 6,
            Some(b"# ninja log v7\n" | b"# ninja log v7\r\n") => 7,
            _ => return log,
        };
        log.size = bytes.len();
        for bytes in lines {
            let Some(line) = bytes.strip_suffix(b"\n") else {
                log.changed = true;
                break;
            };
            let Ok(line) = std::str::from_utf8(line.strip_suffix(b"\r").unwrap_or(line)) else {
                continue;
            };
            let mut fields = line.split('\t');
            let (Some(start), Some(end), Some(mtime), Some(output), Some(hash), None) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            if let (Ok(start), Ok(end), Ok(mtime), Ok(hash)) = (
                start.parse(),
                end.parse(),
                mtime.parse(),
                u64::from_str_radix(hash, 16),
            ) {
                log.total += 1;
                log.entries.insert(
                    output.into(),
                    Entry {
                        start,
                        end,
                        mtime,
                        hash,
                    },
                );
            }
        }
        log
    }

    #[cfg(test)]
    pub(crate) fn record(&mut self, path: &str, entry: Entry) {
        self.entries.insert(path.into(), entry);
    }

    pub(crate) fn append(
        &mut self,
        host: &dyn Host,
        dir: &Path,
        entries: &[(&str, Entry)],
    ) -> Result<(), NinjaError> {
        let mut pending = String::new();
        for &(path, entry) in entries {
            write_entry(&mut pending, path, &entry);
            self.entries.insert(path.into(), entry);
        }
        let over_limit = self.size + pending.len() > MAX_LOG as usize;
        if over_limit {
            warn_limit(host, &dir.join(".ninja_log"), "Compacting the log.");
        }
        if self.size == 0 || self.changed || over_limit {
            return self.write(host, dir);
        }
        host.write(
            &dir.join(".ninja_log"),
            pending.as_bytes(),
            WriteMode::AppendRegular,
        )?;
        self.size += pending.len();
        self.total += entries.len();
        Ok(())
    }

    pub(crate) fn needs_rewrite(&self) -> bool {
        self.changed || (self.total > 100 && self.total > self.entries.len() * 3)
    }

    pub(crate) fn write(&mut self, host: &dyn Host, dir: &Path) -> Result<(), NinjaError> {
        let header = format!("# ninja log v{}\n", self.version);
        let mut text = header.clone();
        for (path, entry) in &self.entries {
            write_entry(&mut text, path, entry);
            if text.len() as u64 > MAX_LOG {
                warn_reset(host, &dir.join(".ninja_log"));
                self.entries.clear();
                text = header;
                break;
            }
        }
        atomic_write(host, &dir.join(".ninja_log"), text.as_bytes())?;
        self.size = text.len();
        self.total = self.entries.len();
        self.changed = false;
        Ok(())
    }

    pub(crate) fn command_hash(&self, command: &str, response: &str) -> u64 {
        let joined;
        let bytes = if response.is_empty() {
            command.as_bytes()
        } else {
            joined = format!("{command};rspfile={response}");
            joined.as_bytes()
        };
        if self.version == 7 {
            rapid_hash(bytes)
        } else {
            murmur_hash(bytes)
        }
    }
}

fn write_entry(text: &mut String, path: &str, entry: &Entry) {
    let _ = writeln!(
        text,
        "{}\t{}\t{}\t{}\t{:x}",
        entry.start, entry.end, entry.mtime, path, entry.hash
    );
}

pub(crate) fn read_log(
    host: &dyn Host,
    path: &Path,
) -> Result<(Option<Vec<u8>>, bool), NinjaError> {
    match read_optional(host, path, MAX_LOG) {
        Err(NinjaError::Host(error)) if error.kind == std::io::ErrorKind::FileTooLarge => {
            warn_reset(host, path);
            Ok((None, true))
        }
        result => result.map(|bytes| (bytes, false)),
    }
}

pub(crate) fn warn_reset(host: &dyn Host, path: &Path) {
    warn_limit(host, path, "Resetting the log.");
}

pub(crate) fn warn_limit(host: &dyn Host, path: &Path, action: &str) {
    host.write_out(
        Stream::Stderr,
        format!(
            "ninja: warning: {} exceeds the size limit. {action}\n",
            path.display()
        )
        .as_bytes(),
    );
}

pub(crate) fn timestamp(time: FileTime, windows: bool) -> i64 {
    if windows {
        time.secs
            .saturating_sub(978_296_800)
            .saturating_mul(10_000_000)
            .saturating_add(i64::from(time.nanos / 100))
    } else {
        time.secs
            .saturating_mul(1_000_000_000)
            .saturating_add(i64::from(time.nanos))
    }
}

fn murmur_hash(bytes: &[u8]) -> u64 {
    const MULTIPLIER: u64 = 0xc6a4_a793_5bd1_e995;
    let mut hash = 0xdeca_fbad_deca_fbadu64 ^ (bytes.len() as u64).wrapping_mul(MULTIPLIER);
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk).wrapping_mul(MULTIPLIER);
        hash ^= (word ^ (word >> 47)).wrapping_mul(MULTIPLIER);
        hash = hash.wrapping_mul(MULTIPLIER);
    }
    if !tail.is_empty() {
        let value = tail.iter().enumerate().fold(0, |acc, (index, &byte)| {
            acc | (u64::from(byte) << (index * 8))
        });
        hash = (hash ^ value).wrapping_mul(MULTIPLIER);
    }
    hash = (hash ^ (hash >> 47)).wrapping_mul(MULTIPLIER);
    hash ^ (hash >> 47)
}

fn read64(bytes: &[u8], offset: usize) -> u64 {
    bytes
        .get(offset..offset + 8)
        .and_then(|word| word.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

fn read32(bytes: &[u8], offset: usize) -> u64 {
    u64::from(
        bytes
            .get(offset..offset + 4)
            .and_then(|word| word.try_into().ok())
            .map_or(0, u32::from_le_bytes),
    )
}

fn product(left: u64, right: u64) -> (u64, u64) {
    let value = u128::from(left) * u128::from(right);
    (value as u64, (value >> 64) as u64)
}

fn mix(left: u64, right: u64) -> u64 {
    let (low, high) = product(left, right);
    low ^ high
}

// Ninja 1.13 uses the original rapidhash algorithm for v7 command hashes.
// The file format uses its default seed and three fixed constants.
fn rapid_hash(bytes: &[u8]) -> u64 {
    const SEED: u64 = 0xbdd8_9aa9_8270_4029;
    const A: u64 = 0x2d35_8dcc_aa6c_78a5;
    const B: u64 = 0x8bb8_4b93_962e_acc9;
    const C: u64 = 0x4b33_a62e_d433_d4a3;
    let length = bytes.len();
    let mut seed = SEED ^ mix(SEED ^ A, B) ^ length as u64;
    let (left, right) = match bytes {
        [] => (0, 0),
        [first, .., last] if length < 4 => {
            let middle = bytes.get(length / 2).copied().unwrap_or(0);
            (
                (u64::from(*first) << 56) | (u64::from(middle) << 32) | u64::from(*last),
                0,
            )
        }
        [byte] => (
            (u64::from(*byte) << 56) | (u64::from(*byte) << 32) | u64::from(*byte),
            0,
        ),
        _ if length <= 16 => {
            let delta = if length < 8 { 0 } else { 4 };
            let end = length - 4;
            (
                (read32(bytes, 0) << 32) | read32(bytes, end),
                (read32(bytes, delta) << 32) | read32(bytes, end - delta),
            )
        }
        _ => {
            let mut tail = bytes;
            if length > 48 {
                let mut lanes = [seed; 3];
                let (chunks, remainder) = bytes.as_chunks::<48>();
                for block in chunks {
                    for ((lane, key), offset) in lanes.iter_mut().zip([A, B, C]).zip([0, 16, 32]) {
                        *lane = mix(
                            read64(block, offset) ^ key,
                            read64(block, offset + 8) ^ *lane,
                        );
                    }
                }
                seed = lanes.into_iter().fold(0, |acc, lane| acc ^ lane);
                tail = remainder;
            }
            if tail.len() > 16 {
                seed = mix(read64(tail, 0) ^ C, read64(tail, 8) ^ seed ^ B);
            }
            if tail.len() > 32 {
                seed = mix(read64(tail, 16) ^ C, read64(tail, 24) ^ seed);
            }
            (read64(bytes, length - 16), read64(bytes, length - 8))
        }
    };
    let (low, high) = product(left ^ B, right ^ seed);
    mix(low ^ A ^ length as u64, high ^ B)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn round_trips_supported_versions() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.create_dir_all(Path::new("/b"))?;
        for version in [5, 6, 7] {
            let mut log = BuildLog {
                version,
                ..BuildLog::default()
            };
            log.record(
                "a.o",
                Entry {
                    start: 0,
                    end: 42,
                    mtime: 12,
                    hash: 34,
                },
            );
            log.write(&host, Path::new("/b"))?;
            let loaded = BuildLog::load(&host, Path::new("/b"))?;
            assert_eq!(loaded.entries, log.entries);
            assert_eq!(loaded.version, log.version);
        }
        Ok(())
    }

    #[test]
    fn matches_ninja_112_murmur_hash() {
        assert_eq!(murmur_hash(b"touch output"), 0x15b9_3689_7d95_93d5);
    }

    #[test]
    fn matches_ninja_113_command_hashes() {
        for (length, hash) in [
            (7, 0xe3ea_f7b8_d970_f857),
            (16, 0xd334_d08a_dbf1_e59d),
            (17, 0xa996_1420_27e4_10d1),
            (32, 0x2926_36f8_c319_3858),
            (33, 0x93f5_e687_a4c4_bb25),
            (48, 0xddde_e024_27cc_c6ce),
            (49, 0x6c38_0369_fb13_44f3),
            (96, 0xca96_0573_bc12_774c),
            (97, 0xab8d_0a89_329a_4540),
            (145, 0xc94a_21f5_6a7a_431d),
        ] {
            let command = format!("true #{}", "z".repeat(length - 6));
            assert_eq!(rapid_hash(command.as_bytes()), hash, "{length}");
        }
    }

    #[test]
    fn ignores_torn_final_entry() {
        let log = BuildLog::parse(b"# ninja log v5\n0\t1\t2\to\t123\n0\t1\t2\to\t456");
        assert_eq!(log.entries.get("o").map(|entry| entry.hash), Some(0x123));
    }
}
