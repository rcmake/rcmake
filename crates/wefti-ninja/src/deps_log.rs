// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::path::Path;

use wefti_host::{Host, WriteMode};

use crate::build_log::{MAX_LOG, read_log, warn_limit, warn_reset};
use crate::graph::MAX_NODES;
use crate::{NinjaError, atomic_write, invalid};

const HEADER: &[u8] = b"# ninjadeps\n\x04\0\0\0";
const DEPS: u32 = 1 << 31;
const MAX_RECORD: usize = (1 << 19) - 1;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Deps {
    pub(crate) mtime: i64,
    pub(crate) inputs: Vec<u32>,
}

pub(crate) struct DepsLog {
    paths: Vec<String>,
    ids: BTreeMap<String, u32>,
    records: BTreeMap<u32, Deps>,
    bytes: Vec<u8>,
    total: usize,
    persisted: usize,
    pub(crate) changed: bool,
}

impl Default for DepsLog {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            ids: BTreeMap::new(),
            records: BTreeMap::new(),
            bytes: HEADER.to_vec(),
            total: 0,
            persisted: 0,
            changed: false,
        }
    }
}

impl DepsLog {
    pub(crate) fn load(host: &dyn Host, dir: &Path) -> Result<Self, NinjaError> {
        let (bytes, reset) = read_log(host, &dir.join(".ninja_deps"))?;
        let mut log = bytes.map_or_else(Self::default, Self::parse);
        log.changed |= reset;
        Ok(log)
    }

    fn parse(mut bytes: Vec<u8>) -> Self {
        let mut log = Self::default();
        let Some(mut rest) = bytes.strip_prefix(HEADER) else {
            return log;
        };
        let mut complete = HEADER.len();
        while let Some((header, next)) = rest.split_first_chunk::<4>() {
            let header = u32::from_le_bytes(*header);
            let size = (header & !DEPS) as usize;
            if size == 0 || size > MAX_RECORD || !size.is_multiple_of(4) {
                break;
            }
            let Some((record, next)) = next.split_at_checked(size) else {
                break;
            };
            if log.parse_record(header & DEPS != 0, record).is_none() {
                break;
            }
            rest = next;
            complete += size + 4;
        }
        log.changed = complete < bytes.len();
        log.persisted = if log.changed { 0 } else { complete };
        bytes.truncate(complete);
        log.bytes = bytes;
        log
    }

    fn parse_record(&mut self, is_deps: bool, record: &[u8]) -> Option<()> {
        if is_deps {
            let (output, rest) = record.split_first_chunk::<4>()?;
            let output = u32::from_le_bytes(*output);
            let (mtime, rest) = rest.split_first_chunk::<8>()?;
            let mtime = i64::from_le_bytes(*mtime);
            let mut inputs = Vec::with_capacity(rest.len() / 4);
            self.paths.get(output as usize)?;
            for &word in rest.as_chunks::<4>().0 {
                let id = u32::from_le_bytes(word);
                self.paths.get(id as usize)?;
                inputs.push(id);
            }
            self.records.insert(output, Deps { mtime, inputs });
            self.total += 1;
        } else {
            let (path, checksum) = record.split_last_chunk::<4>()?;
            let id = self.paths.len() as u32;
            if self.paths.len() >= MAX_NODES || u32::from_le_bytes(*checksum) != !id {
                return None;
            }
            let text = std::str::from_utf8(path).ok()?.trim_end_matches('\0');
            if text.is_empty() || text.contains('\0') || self.ids.contains_key(text) {
                return None;
            }
            self.ids.insert(text.into(), id);
            self.paths.push(text.into());
        }
        Some(())
    }

    pub(crate) fn get(&self, path: &str) -> Option<&Deps> {
        self.records.get(self.ids.get(path)?)
    }

    pub(crate) fn path(&self, id: u32) -> &str {
        self.paths.get(id as usize).map_or("", String::as_str)
    }

    pub(crate) fn outputs(&self) -> impl Iterator<Item = &str> {
        self.records.keys().map(|&id| self.path(id))
    }

    fn intern(&mut self, path: &str) -> Result<u32, NinjaError> {
        if let Some(&id) = self.ids.get(path) {
            return Ok(id);
        }
        let size = path.len().next_multiple_of(4) + 4;
        if path.is_empty()
            || path.contains('\0')
            || size > MAX_RECORD
            || self.paths.len() >= MAX_NODES
        {
            return Err(invalid(
                "Invalid path or path limit exceeded in Ninja deps log",
            ));
        }
        let id = self.paths.len() as u32;
        self.ensure_room(size + 4)?;
        self.bytes.extend_from_slice(&(size as u32).to_le_bytes());
        self.bytes.extend_from_slice(path.as_bytes());
        self.bytes
            .resize(self.bytes.len() + size - 4 - path.len(), 0);
        self.bytes.extend_from_slice(&(!id).to_le_bytes());
        self.ids.insert(path.into(), id);
        self.paths.push(path.into());
        self.changed = true;
        Ok(id)
    }

    fn ensure_room(&self, bytes: usize) -> Result<(), NinjaError> {
        if self.bytes.len().saturating_add(bytes) as u64 > MAX_LOG {
            return Err(invalid("Ninja deps log exceeds the size limit"));
        }
        Ok(())
    }

    pub(crate) fn record_edge(
        &mut self,
        host: &dyn Host,
        dir: &Path,
        outputs: &[(&str, i64)],
        inputs: &[String],
    ) -> Result<(), NinjaError> {
        let path = dir.join(".ninja_deps");
        let room = |log: &Self| {
            let (new_paths, size) = inputs
                .iter()
                .map(String::as_str)
                .chain(outputs.iter().map(|&(path, _)| path))
                .filter(|path| !log.ids.contains_key(*path))
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .fold((0, 0usize), |(count, size), path| {
                    (
                        count + 1,
                        size.saturating_add(path.len().next_multiple_of(4) + 8),
                    )
                });
            let records = outputs
                .len()
                .saturating_mul(inputs.len().saturating_mul(4) + 16);
            log.bytes.len().saturating_add(size).saturating_add(records) <= MAX_LOG as usize
                && log.paths.len() + new_paths <= MAX_NODES
        };
        if !room(self) {
            warn_limit(host, &path, "Compacting the log.");
            self.recompact(|_| true)?;
            if !room(self) {
                warn_reset(host, &path);
                *self = Self::default();
            }
            if !room(self) {
                return self.write(host, dir, |_| true);
            }
        }
        for &(output, mtime) in outputs {
            self.record(output, mtime, inputs)?;
        }
        if self.persisted == 0 {
            atomic_write(host, &path, &self.bytes)?;
        } else if let Some(pending) = self
            .bytes
            .get(self.persisted..)
            .filter(|bytes| !bytes.is_empty())
        {
            host.write(&path, pending, WriteMode::AppendRegular)?;
        }
        self.persisted = self.bytes.len();
        self.changed = false;
        Ok(())
    }

    pub(crate) fn needs_rewrite(&self) -> bool {
        self.changed || (self.total > 100 && self.total > self.records.len() * 3)
    }

    fn record(&mut self, path: &str, mtime: i64, inputs: &[String]) -> Result<(), NinjaError> {
        let size = inputs.len().saturating_mul(4).saturating_add(12);
        if size > MAX_RECORD {
            return Err(invalid("Too many header dependencies for one Ninja output"));
        }
        let output = self.intern(path)?;
        let inputs = inputs
            .iter()
            .map(|path| self.intern(path))
            .collect::<Result<Vec<_>, _>>()?;
        let deps = Deps { mtime, inputs };
        if self.records.get(&output) == Some(&deps) {
            return Ok(());
        }
        self.ensure_room(size + 4)?;
        self.bytes
            .extend_from_slice(&(size as u32 | DEPS).to_le_bytes());
        self.bytes.extend_from_slice(&output.to_le_bytes());
        self.bytes.extend_from_slice(&mtime.to_le_bytes());
        for input in &deps.inputs {
            self.bytes.extend_from_slice(&input.to_le_bytes());
        }
        self.records.insert(output, deps);
        self.total += 1;
        self.changed = true;
        Ok(())
    }

    pub(crate) fn recompact(&mut self, keep: impl Fn(&str) -> bool) -> Result<(), NinjaError> {
        let mut result = Self::default();
        for (&id, deps) in &self.records {
            let path = self.path(id);
            if keep(path) {
                let inputs = deps
                    .inputs
                    .iter()
                    .map(|&input| self.path(input).to_owned())
                    .collect::<Vec<_>>();
                result.record(path, deps.mtime, &inputs)?;
            }
        }
        result.changed = true;
        *self = result;
        Ok(())
    }

    pub(crate) fn write(
        &mut self,
        host: &dyn Host,
        dir: &Path,
        keep: impl Fn(&str) -> bool,
    ) -> Result<(), NinjaError> {
        if self.total > self.records.len() * 3 {
            self.recompact(keep)?;
        }
        atomic_write(host, &dir.join(".ninja_deps"), &self.bytes)?;
        self.persisted = self.bytes.len();
        self.changed = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn round_trips_v4_and_compacts_dead_records() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        let dir = Path::new("/b");
        host.create_dir_all(dir)?;
        let mut log = DepsLog::default();
        for time in 0..6 {
            log.record("file.o", time, &[format!("h{time}.h")])?;
        }
        log.write(&host, dir, |_| true)?;
        let log = DepsLog::load(&host, dir)?;
        let entry = log.get("file.o").ok_or_else(|| invalid("Missing entry"))?;
        assert_eq!(entry.mtime, 5);
        assert_eq!(log.path(entry.inputs[0]), "h5.h");
        assert_eq!(log.paths.len(), 2);
        assert_eq!(log.total, 1);
        Ok(())
    }

    #[test]
    fn recovers_complete_records_before_a_torn_write() -> Result<(), NinjaError> {
        let mut log = DepsLog::default();
        log.record("foo", 52, &["bar".into()])?;
        log.bytes.extend_from_slice(&[7, 7, 7]);
        let log = DepsLog::parse(log.bytes);
        assert!(log.changed);
        assert_eq!(log.get("foo").map(|entry| entry.mtime), Some(52));
        Ok(())
    }
}
