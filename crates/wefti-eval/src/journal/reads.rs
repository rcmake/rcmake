//! Entry reads of hierarchical replay units.
//!
//! A unit records each piece of interpreter state that it reads from outside itself:
//! a state that existed at unit entry and that the unit did not write first. Each read
//! stores a digest of the observed state. A recorded unit can replay only when each
//! read gives the same digest in the live interpreter at unit entry.
//!
//! The hooks are complete by construction for the state that a unit may observe:
//!
//! - every variable lookup goes through `VarStack`, which records the read;
//! - each cache lookup of the evaluator records the read, and the cache commands that
//!   a unit may run record the entries that they name before they run;
//! - command dispatch and `if(COMMAND)` record the command binding;
//! - `if(TARGET)` and `if(TEST)` record the name lookup;
//! - deferred-call queries record the queue;
//! - the global property reads of the allowlisted commands record the value.
//!
//! Every other model query is not on the unit command allowlist, so a unit that runs
//! one is opaque. Host reads go through the recording host (`journal::host`).

use super::archive::{ArchiveError, Reader, Writer};
use super::{JournalDigest, trace::JournalHasher};

/// One piece of interpreter state that a unit read at entry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnitRead {
    /// The innermost binding of a normal variable.
    Variable(Vec<u8>),
    /// A cache entry: value, type, help, advanced flag, and properties.
    Cache(Vec<u8>),
    /// The binding of a command name (lowercase): built-in, user command, or none.
    Command(Vec<u8>),
    /// The result of `if(TARGET <name>)` in the unit directory.
    Target(Vec<u8>),
    /// The result of `if(TEST <name>)` in the unit directory.
    Test(Vec<u8>),
    /// The deferred-call queue of the directory with this binary directory.
    DeferQueue(Vec<u8>),
    /// The counter of generated deferred-call identifiers.
    DeferCounter,
    /// The value of a global property.
    GlobalProperty(Vec<u8>),
}

/// Kind of a [`UnitRead`], in the order of the [`UnitRead`] variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    Cache,
    Command,
    Target,
    Test,
    DeferQueue,
    DeferCounter,
    GlobalProperty,
}

impl ReadKind {
    /// Number of kinds.
    pub(super) const COUNT: usize = 7;

    /// Each kind, in the order of the [`UnitRead`] variants.
    pub(super) const ALL: [Self; Self::COUNT] = [
        Self::Cache,
        Self::Command,
        Self::Target,
        Self::Test,
        Self::DeferQueue,
        Self::DeferCounter,
        Self::GlobalProperty,
    ];

    /// The read of this kind for `name`. [`Self::DeferCounter`] ignores `name`.
    pub(super) fn read(self, name: Vec<u8>) -> UnitRead {
        match self {
            Self::Cache => UnitRead::Cache(name),
            Self::Command => UnitRead::Command(name),
            Self::Target => UnitRead::Target(name),
            Self::Test => UnitRead::Test(name),
            Self::DeferQueue => UnitRead::DeferQueue(name),
            Self::DeferCounter => UnitRead::DeferCounter,
            Self::GlobalProperty => UnitRead::GlobalProperty(name),
        }
    }
}

impl UnitRead {
    /// Name bytes of the read, or an empty slice for [`Self::DeferCounter`].
    #[must_use]
    pub fn name(&self) -> &[u8] {
        match self {
            Self::Variable(name)
            | Self::Cache(name)
            | Self::Command(name)
            | Self::Target(name)
            | Self::Test(name)
            | Self::DeferQueue(name)
            | Self::GlobalProperty(name) => name,
            Self::DeferCounter => &[],
        }
    }

    fn tag(&self) -> u8 {
        match self {
            Self::Variable(_) => 1,
            Self::Cache(_) => 2,
            Self::Command(_) => 3,
            Self::Target(_) => 4,
            Self::Test(_) => 5,
            Self::DeferQueue(_) => 6,
            Self::DeferCounter => 7,
            Self::GlobalProperty(_) => 8,
        }
    }

    pub(super) fn write(&self, out: &mut Writer, value: Option<&JournalDigest>) {
        out.u8(self.tag());
        if !matches!(self, Self::DeferCounter) {
            out.str(self.name());
        }
        match value {
            None => out.u8(0),
            Some(digest) => {
                out.u8(1);
                out.digest(digest.as_bytes());
            }
        }
    }

    pub(super) fn read(
        input: &mut Reader<'_>,
    ) -> Result<(Self, Option<JournalDigest>), ArchiveError> {
        let tag = input.u8()?;
        let read = match tag {
            7 => Self::DeferCounter,
            1..=6 | 8 => {
                let name = input.str()?;
                match tag {
                    1 => Self::Variable(name),
                    2 => Self::Cache(name),
                    3 => Self::Command(name),
                    4 => Self::Target(name),
                    5 => Self::Test(name),
                    6 => Self::DeferQueue(name),
                    _ => Self::GlobalProperty(name),
                }
            }
            _ => return Err(ArchiveError::Malformed),
        };
        let value = match input.u8()? {
            0 => None,
            1 => Some(JournalDigest::from_bytes(input.digest()?)),
            _ => return Err(ArchiveError::Malformed),
        };
        Ok((read, value))
    }
}

/// Digest of a present boolean fact (`if(TARGET)`, `if(TEST)`).
pub(super) fn present() -> JournalDigest {
    JournalHasher::new(b"unit-present").finish()
}
