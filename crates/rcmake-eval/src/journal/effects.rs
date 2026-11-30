//! Effects of hierarchical replay units.
//!
//! A unit records each change that it makes to state outside itself. A replayed unit
//! applies the recorded effects in order instead of running its commands. Effects are
//! final states (variables, cache entries) or ordered events (outputs, command
//! definitions, deferred calls). The effect digest is a Merkle digest: the digest of
//! the ordered list of per-effect digests.
//!
//! A unit that changes the project model or other interpreter state through a path
//! that has no effect here is opaque. It runs live in each configure.

use rcmake_base::BString;
use rcmake_diag::{DiagAction, DiagCategory, DiagState, PolicyId, PolicyMap, PolicyStatus};
use rcmake_model::{CacheEntry, CacheType, PropertyMap};
use rcmake_syntax::{ArgKind, Argument, CommandInvocation};

use super::archive::{ArchiveError, Reader, Writer};
use super::{JournalDigest, trace::JournalHasher};

/// Output stream of an [`UnitEffect::Output`].
pub(super) const STDOUT: u8 = 1;
/// Output stream of an [`UnitEffect::Output`].
pub(super) const STDERR: u8 = 2;

/// Most items in one collection of an effect: cache entry properties, command
/// parameters, or deferred-call arguments.
pub(super) const MAX_EFFECT_ITEMS: usize = 1 << 16;

/// Most bytes of one [`UnitEffect::WriteFile`]. A unit that writes a larger file is
/// opaque.
pub(super) const MAX_WRITE_FILE_BYTES: usize = 1 << 20;

/// Most bytes of all [`UnitEffect::WriteFile`] effects in one unit frame or in one
/// archive.
pub(super) const MAX_WRITE_TOTAL_BYTES: usize = 16 << 20;

/// Permission bits that a [`UnitEffect::WriteFile`] can set.
const MODE_BITS: u32 = 0o7777;

/// How a replayed [`UnitEffect::WriteFile`] writes its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteKind {
    /// `configure_file()` and `file(CONFIGURE)`: write only when the file content
    /// differs, so that an unchanged file keeps its modification time.
    IfDifferent,
    /// `file(WRITE)` and `file(APPEND)`: always write, so that the file gets a new
    /// modification time as in a live run.
    Always,
}

impl WriteKind {
    fn code(self) -> u8 {
        match self {
            Self::IfDifferent => 1,
            Self::Always => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::IfDifferent),
            2 => Some(Self::Always),
            _ => None,
        }
    }
}

/// A cache entry in an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheRecord {
    value: Vec<u8>,
    ty: Vec<u8>,
    help: Vec<u8>,
    advanced: bool,
    props: Vec<(Vec<u8>, Vec<u8>)>,
}

impl CacheRecord {
    pub(super) fn capture(entry: &CacheEntry) -> Self {
        Self {
            value: entry.value.to_vec(),
            ty: entry.ty.as_str().as_bytes().to_vec(),
            help: entry.help.to_vec(),
            advanced: entry.advanced,
            props: entry
                .props
                .names()
                .into_iter()
                .filter_map(|name| Some((name.to_vec(), entry.props.get(&name)?.to_vec())))
                .collect(),
        }
    }

    pub(super) fn restore(&self) -> Option<CacheEntry> {
        let mut props = PropertyMap::default();
        for (name, value) in &self.props {
            if props.get(name).is_some() {
                return None;
            }
            props.set(name.as_slice().into(), value.as_slice().into());
        }
        Some(CacheEntry {
            value: self.value.as_slice().into(),
            ty: CacheType::parse(&self.ty)?,
            help: self.help.as_slice().into(),
            advanced: self.advanced,
            props,
        })
    }

    /// The digest of a cache entry. It is the value of a [`super::UnitRead::Cache`] read.
    pub(super) fn digest_of(entry: &CacheEntry) -> JournalDigest {
        Self::capture(entry).digest()
    }

    fn digest(&self) -> JournalDigest {
        let mut hash = JournalHasher::new(b"unit-cache-entry");
        self.hash_into(&mut hash);
        hash.finish()
    }

    fn hash_into(&self, hash: &mut JournalHasher) {
        hash.field(1, &self.value);
        hash.field(2, &self.ty);
        hash.field(3, &self.help);
        hash.bool(4, self.advanced);
        hash.usize(5, self.props.len());
        for (name, value) in &self.props {
            hash.field(6, name);
            hash.field(7, value);
        }
    }

    fn write(&self, out: &mut Writer) {
        out.bytes(&self.value);
        out.str(&self.ty);
        out.bytes(&self.help);
        out.bool(self.advanced);
        out.len::<(Vec<u8>, Vec<u8>)>(self.props.len(), MAX_EFFECT_ITEMS);
        for (name, value) in &self.props {
            out.str(name);
            out.bytes(value);
        }
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        let value = input.bytes()?;
        let ty = input.str()?;
        let help = input.bytes()?;
        let advanced = input.bool()?;
        let props = input.list(2, MAX_EFFECT_ITEMS, |input| {
            Ok((input.str()?, input.bytes()?))
        })?;
        Ok(Self {
            value,
            ty,
            help,
            advanced,
            props,
        })
    }
}

/// A user command definition in an effect.
///
/// The record holds no body. Replay reads the defining file again, finds the
/// `function()` or `macro()` command at the recorded line, and checks the body digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRecord {
    pub(super) macro_kind: bool,
    pub(super) name: Vec<u8>,
    pub(super) params: Vec<Vec<u8>>,
    pub(super) file: Vec<u8>,
    pub(super) line: u32,
    pub(super) body: JournalDigest,
    pub(super) policies: Vec<u8>,
    pub(super) diags: Vec<u8>,
}

impl CommandRecord {
    fn hash_into(&self, hash: &mut JournalHasher) {
        hash.bool(1, self.macro_kind);
        hash.field(2, &self.name);
        hash.usize(3, self.params.len());
        for param in &self.params {
            hash.field(4, param);
        }
        hash.field(5, &self.file);
        hash.u32(6, self.line);
        hash.field(7, self.body.as_bytes());
        hash.field(8, &self.policies);
        hash.field(9, &self.diags);
    }

    fn write(&self, out: &mut Writer) {
        out.bool(self.macro_kind);
        out.str(&self.name);
        out.len::<Vec<u8>>(self.params.len(), MAX_EFFECT_ITEMS);
        for param in &self.params {
            out.str(param);
        }
        out.str(&self.file);
        out.u32(self.line);
        out.digest(self.body.as_bytes());
        out.bytes(&self.policies);
        out.bytes(&self.diags);
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        let macro_kind = input.bool()?;
        let name = input.str()?;
        let params = input.list(1, MAX_EFFECT_ITEMS, Reader::str)?;
        Ok(Self {
            macro_kind,
            name,
            params,
            file: input.str()?,
            line: input.u32()?,
            body: JournalDigest::from_bytes(input.digest()?),
            policies: input.bytes()?,
            diags: input.bytes()?,
        })
    }
}

/// Pack a policy map: two bits for each policy (0 unset, 1 `OLD`, 2 `NEW`).
pub(super) fn pack_policies(map: &PolicyMap) -> Vec<u8> {
    const MAX_ID: usize = rcmake_diag::generated_policies::MAX_POLICY_ID as usize;
    let mut packed = vec![0_u8; (MAX_ID + 1).div_ceil(4)];
    for id in 0..=MAX_ID {
        let code = match map.get(PolicyId::new(id as u16)) {
            PolicyStatus::Warn => 0_u8,
            PolicyStatus::Old => 1_u8,
            PolicyStatus::New => 2_u8,
        };
        if code != 0
            && let Some(slot) = packed.get_mut(id / 4)
        {
            *slot |= code << ((id % 4) * 2);
        }
    }
    packed
}

/// Unpack a policy map that [`pack_policies`] packed.
pub(super) fn unpack_policies(packed: &[u8]) -> Option<PolicyMap> {
    const MAX_ID: usize = rcmake_diag::generated_policies::MAX_POLICY_ID as usize;
    if packed.len() != (MAX_ID + 1).div_ceil(4) {
        return None;
    }
    let mut map = PolicyMap::default();
    for id in 0..=MAX_ID {
        let code = (packed.get(id / 4)? >> ((id % 4) * 2)) & 3;
        let status = match code {
            0 => continue,
            1 => PolicyStatus::Old,
            2 => PolicyStatus::New,
            _ => return None,
        };
        map.set(PolicyId::new(id as u16), status).ok()?;
    }
    Some(map)
}

/// Pack a diagnostic state: one action byte for each category.
pub(super) fn pack_diags(state: &DiagState) -> Vec<u8> {
    DiagCategory::ALL
        .iter()
        .map(|category| state.get(*category) as u8)
        .collect()
}

/// Unpack a diagnostic state that [`pack_diags`] packed.
pub(super) fn unpack_diags(packed: &[u8]) -> Option<DiagState> {
    if packed.len() != DiagCategory::ALL.len() {
        return None;
    }
    let mut state = DiagState::default();
    for (category, code) in DiagCategory::ALL.iter().zip(packed) {
        let action = match code {
            0 => DiagAction::Ignore,
            1 => DiagAction::Warn,
            2 => DiagAction::SendError,
            3 => DiagAction::FatalError,
            _ => return None,
        };
        state.set(*category, action, false);
    }
    (pack_diags(&state) == packed).then_some(state)
}

/// Digest of the commands of a user command body.
pub(super) fn body_digest(cmds: &[CommandInvocation]) -> JournalDigest {
    let mut hash = JournalHasher::new(b"unit-command-body");
    hash.usize(1, cmds.len());
    for cmd in cmds {
        hash.field(2, &cmd.name);
        hash.u32(3, cmd.line);
        hash.usize(4, cmd.args.len());
        for arg in &cmd.args {
            hash.u8(5, arg_kind_code(arg.kind));
            hash.field(6, &arg.text);
            hash.u32(7, arg.line);
        }
    }
    hash.finish()
}

fn arg_kind_code(kind: ArgKind) -> u8 {
    match kind {
        ArgKind::Unquoted => 0,
        ArgKind::Quoted => 1,
        ArgKind::Bracket => 2,
    }
}

fn arg_kind(code: u8) -> Option<ArgKind> {
    match code {
        0 => Some(ArgKind::Unquoted),
        1 => Some(ArgKind::Quoted),
        2 => Some(ArgKind::Bracket),
        _ => None,
    }
}

/// A deferred call in an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferRecord {
    pub(super) dir: Vec<u8>,
    pub(super) id: Vec<u8>,
    pub(super) file: Vec<u8>,
    pub(super) command: Vec<u8>,
    pub(super) line: u32,
    pub(super) args: Vec<(u8, Vec<u8>, u32)>,
}

impl DeferRecord {
    pub(super) fn capture(dir: &[u8], id: &[u8], file: &[u8], cmd: &CommandInvocation) -> Self {
        Self {
            dir: dir.to_vec(),
            id: id.to_vec(),
            file: file.to_vec(),
            command: cmd.name.to_vec(),
            line: cmd.line,
            args: cmd
                .args
                .iter()
                .map(|arg| (arg_kind_code(arg.kind), arg.text.to_vec(), arg.line))
                .collect(),
        }
    }

    /// The raw arguments of the call.
    pub(super) fn arguments(&self) -> Option<Vec<Argument>> {
        self.args
            .iter()
            .map(|(kind, text, line)| {
                Some(Argument {
                    kind: arg_kind(*kind)?,
                    text: BString::from(text.as_slice()),
                    line: *line,
                    span: 0..0,
                })
            })
            .collect()
    }

    fn hash_into(&self, hash: &mut JournalHasher) {
        hash.field(1, &self.dir);
        hash.field(2, &self.id);
        hash.field(3, &self.file);
        hash.field(4, &self.command);
        hash.u32(5, self.line);
        hash.usize(6, self.args.len());
        for (kind, text, line) in &self.args {
            hash.u8(7, *kind);
            hash.field(8, text);
            hash.u32(9, *line);
        }
    }

    fn write(&self, out: &mut Writer) {
        out.str(&self.dir);
        out.str(&self.id);
        out.str(&self.file);
        out.str(&self.command);
        out.u32(self.line);
        out.len::<(u8, Vec<u8>, u32)>(self.args.len(), MAX_EFFECT_ITEMS);
        for (kind, text, line) in &self.args {
            out.u8(*kind);
            out.bytes(text);
            out.u32(*line);
        }
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        let dir = input.str()?;
        let id = input.str()?;
        let file = input.str()?;
        let command = input.str()?;
        let line = input.u32()?;
        let args = input.list(3, MAX_EFFECT_ITEMS, |input| {
            let kind = input.u8()?;
            arg_kind(kind).ok_or(ArchiveError::Malformed)?;
            Ok((kind, input.bytes()?, input.u32()?))
        })?;
        Ok(Self {
            dir,
            id,
            file,
            command,
            line,
            args,
        })
    }
}

/// One change that a unit makes to state outside itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnitEffect {
    /// The final binding of a variable in a scope that existed at unit entry.
    Variable {
        /// Index of the scope in the variable stack (0 is the outermost scope).
        scope: u32,
        /// Variable name.
        name: Vec<u8>,
        /// The value, or `None` for a binding that hides outer bindings (`unset`).
        value: Option<Vec<u8>>,
    },
    /// The final state of a cache entry.
    Cache {
        /// Entry name.
        name: Vec<u8>,
        /// The entry, or `None` for a removed entry.
        entry: Option<CacheRecord>,
    },
    /// A `function()` or `macro()` definition.
    Command(CommandRecord),
    /// A macro name appended to the `MACROS` directory property.
    DirectoryMacro {
        /// Macro name.
        name: Vec<u8>,
    },
    /// A call queued with `cmake_language(DEFER CALL)`.
    Defer(DeferRecord),
    /// The final counter of generated deferred-call identifiers.
    DeferCounter {
        /// The next identifier number.
        next: u64,
    },
    /// Bytes written to standard output or standard error.
    Output {
        /// `1` for standard output, `2` for standard error.
        stream: u8,
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// A command-line cache variable that the unit used.
    MarkUsed {
        /// Variable name.
        name: Vec<u8>,
    },
    /// A listfile appended to the listfiles of the unit directory (the
    /// `cmMakefile::ListFiles` dependencies of the build system).
    Listfile {
        /// Absolute path of the listfile.
        path: Vec<u8>,
    },
    /// The final content of a file that the unit wrote (`configure_file()`,
    /// `file(WRITE|APPEND|CONFIGURE)`).
    WriteFile {
        /// Absolute path of the file, with `/` separators.
        path: Vec<u8>,
        /// SHA-256 digest of `bytes`.
        digest: JournalDigest,
        /// How a replay writes the file.
        kind: WriteKind,
        /// Permission bits that the unit set on the file, if it set them.
        mode: Option<u32>,
        /// The file content.
        bytes: Vec<u8>,
    },
    /// A directory that the unit created (`file(MAKE_DIRECTORY)`, or the parent
    /// directory of a written file).
    MakeDir {
        /// Absolute path of the directory, with `/` separators.
        path: Vec<u8>,
    },
}

impl UnitEffect {
    /// The digest of this effect.
    #[must_use]
    pub fn digest(&self) -> JournalDigest {
        let mut hash = JournalHasher::new(b"unit-effect");
        match self {
            Self::Variable { scope, name, value } => {
                hash.u8(0, 1);
                hash.u32(1, *scope);
                hash.field(2, name);
                hash.opt_bytes(3, value.as_deref());
            }
            Self::Cache { name, entry } => {
                hash.u8(0, 2);
                hash.field(1, name);
                match entry {
                    None => hash.u8(2, 0),
                    Some(entry) => {
                        hash.u8(2, 1);
                        entry.hash_into(&mut hash);
                    }
                }
            }
            Self::Command(record) => {
                hash.u8(0, 3);
                record.hash_into(&mut hash);
            }
            Self::DirectoryMacro { name } => {
                hash.u8(0, 4);
                hash.field(1, name);
            }
            Self::Defer(record) => {
                hash.u8(0, 5);
                record.hash_into(&mut hash);
            }
            Self::DeferCounter { next } => {
                hash.u8(0, 6);
                hash.u64(1, *next);
            }
            Self::Output { stream, bytes } => {
                hash.u8(0, 7);
                hash.u8(1, *stream);
                hash.field(2, bytes);
            }
            Self::MarkUsed { name } => {
                hash.u8(0, 8);
                hash.field(1, name);
            }
            Self::Listfile { path } => {
                hash.u8(0, 9);
                hash.field(1, path);
            }
            Self::WriteFile {
                path,
                digest,
                kind,
                mode,
                bytes: _,
            } => {
                hash.u8(0, 10);
                hash.field(1, path);
                hash.field(2, digest.as_bytes());
                hash.u8(3, kind.code());
                match mode {
                    None => hash.u8(4, 0),
                    Some(mode) => {
                        hash.u8(4, 1);
                        hash.u32(5, *mode);
                    }
                }
            }
            Self::MakeDir { path } => {
                hash.u8(0, 11);
                hash.field(1, path);
            }
        }
        hash.finish()
    }

    pub(super) fn write(&self, out: &mut Writer) {
        match self {
            Self::Variable { scope, name, value } => {
                out.u8(1);
                out.u32(*scope);
                out.str(name);
                out.opt_bytes(value.as_deref());
            }
            Self::Cache { name, entry } => {
                out.u8(2);
                out.str(name);
                match entry {
                    None => out.u8(0),
                    Some(entry) => {
                        out.u8(1);
                        entry.write(out);
                    }
                }
            }
            Self::Command(record) => {
                out.u8(3);
                record.write(out);
            }
            Self::DirectoryMacro { name } => {
                out.u8(4);
                out.str(name);
            }
            Self::Defer(record) => {
                out.u8(5);
                record.write(out);
            }
            Self::DeferCounter { next } => {
                out.u8(6);
                out.varint(*next);
            }
            Self::Output { stream, bytes } => {
                out.u8(7);
                out.u8(*stream);
                out.bytes(bytes);
            }
            Self::MarkUsed { name } => {
                out.u8(8);
                out.str(name);
            }
            Self::Listfile { path } => {
                out.u8(9);
                out.str(path);
            }
            Self::WriteFile {
                path,
                digest,
                kind,
                mode,
                bytes,
            } => {
                out.u8(10);
                out.str(path);
                out.digest(digest.as_bytes());
                out.u8(kind.code());
                match mode {
                    None => out.u8(0),
                    Some(mode) => {
                        out.u8(1);
                        out.u32(*mode);
                    }
                }
                out.bytes(bytes);
            }
            Self::MakeDir { path } => {
                out.u8(11);
                out.str(path);
            }
        }
    }

    pub(super) fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        Ok(match input.u8()? {
            1 => Self::Variable {
                scope: input.u32()?,
                name: input.str()?,
                value: input.opt_bytes()?,
            },
            2 => {
                let name = input.str()?;
                let entry = match input.u8()? {
                    0 => None,
                    1 => Some(CacheRecord::read(input)?),
                    _ => return Err(ArchiveError::Malformed),
                };
                Self::Cache { name, entry }
            }
            3 => Self::Command(CommandRecord::read(input)?),
            4 => Self::DirectoryMacro { name: input.str()? },
            5 => Self::Defer(DeferRecord::read(input)?),
            6 => Self::DeferCounter {
                next: input.varint()?,
            },
            7 => {
                let stream = input.u8()?;
                if stream != STDOUT && stream != STDERR {
                    return Err(ArchiveError::Malformed);
                }
                Self::Output {
                    stream,
                    bytes: input.bytes()?,
                }
            }
            8 => Self::MarkUsed { name: input.str()? },
            9 => Self::Listfile { path: input.str()? },
            10 => Self::read_write_file(input)?,
            11 => Self::MakeDir { path: input.str()? },
            _ => return Err(ArchiveError::Malformed),
        })
    }

    /// Read the fields of a [`Self::WriteFile`]. Reject an unknown kind, a mode with
    /// bits besides the permission bits, a file above [`MAX_WRITE_FILE_BYTES`], and a
    /// digest that does not match the bytes.
    fn read_write_file(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        let path = input.str()?;
        let digest = JournalDigest::from_bytes(input.digest()?);
        let kind = WriteKind::from_code(input.u8()?).ok_or(ArchiveError::Malformed)?;
        let mode = match input.u8()? {
            0 => None,
            1 => match input.u32()? {
                mode if mode & !MODE_BITS == 0 => Some(mode),
                _ => return Err(ArchiveError::Malformed),
            },
            _ => return Err(ArchiveError::Malformed),
        };
        let bytes = input.bytes()?;
        if bytes.len() > MAX_WRITE_FILE_BYTES || JournalDigest::hash(&bytes) != digest {
            return Err(ArchiveError::Malformed);
        }
        Ok(Self::WriteFile {
            path,
            digest,
            kind,
            mode,
            bytes,
        })
    }

    /// The number of file bytes of a [`Self::WriteFile`], or `0`.
    pub(super) fn write_bytes(&self) -> usize {
        match self {
            Self::WriteFile { bytes, .. } => bytes.len(),
            _ => 0,
        }
    }
}

/// Merkle digest of an ordered effect list.
pub(super) fn effect_digest(effects: &[UnitEffect]) -> JournalDigest {
    let mut hash = JournalHasher::new(b"unit-effects");
    hash.usize(1, effects.len());
    for effect in effects {
        hash.field(2, effect.digest().as_bytes());
    }
    hash.finish()
}

/// Digest of the output effects of an ordered effect list.
pub(super) fn output_digest(effects: &[UnitEffect]) -> JournalDigest {
    let mut hash = JournalHasher::new(b"unit-output");
    for effect in effects {
        if let UnitEffect::Output { stream, bytes } = effect {
            hash.u8(1, *stream);
            hash.field(2, bytes);
        }
    }
    hash.finish()
}
