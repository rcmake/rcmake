//! Recording and verification for configure replay.

#![forbid(unsafe_code)]

use wefti_expr::ExpandedArg;

#[cfg(feature = "replay")]
mod activate;
#[cfg(feature = "replay")]
mod archive;
#[cfg(feature = "replay")]
mod binary;
#[cfg(feature = "replay")]
mod codec;
#[cfg(feature = "replay")]
mod effects;
#[cfg(feature = "replay")]
mod frame;
#[cfg(feature = "replay")]
mod generation;
#[cfg(feature = "replay")]
mod host;
#[cfg(feature = "replay")]
mod inputs;
#[cfg(feature = "replay")]
mod leaf;
#[cfg(feature = "replay")]
mod noop;
#[cfg(feature = "replay")]
mod reads;
#[cfg(feature = "replay")]
mod receipts;
#[cfg(feature = "replay")]
mod region;
#[cfg(feature = "replay")]
mod replay;
#[cfg(feature = "replay")]
mod setup;
#[cfg(feature = "replay")]
mod trace;
#[cfg(feature = "replay")]
mod unit;

#[cfg(feature = "replay")]
pub(crate) use activate::ReplayState;

#[cfg(feature = "replay")]
pub use activate::{
    ExecutableDigestSource, REPLAY_UNIT_ARCHIVE, ReplayHost, SharedExecutableDigest,
};
#[cfg(feature = "replay")]
pub use effects::{CacheRecord, CommandRecord, DeferRecord, UnitEffect, WriteKind};
#[cfg(feature = "replay")]
pub use frame::{EncodeError, EncodeJson, JsonSink, ObjectWriter};
#[cfg(feature = "replay")]
pub use generation::{GenerationDomainDigests, GenerationSkipDecision, MAX_FILEGEN_REQUESTS};
#[cfg(feature = "replay")]
pub use inputs::{ReplaySetupInputs, resolve_setup_file};
#[cfg(feature = "replay")]
pub use noop::{NOOP_FILE, NoopCheck, NoopHit, NoopReason};
#[cfg(feature = "replay")]
pub use reads::UnitRead;
#[cfg(feature = "replay")]
pub use receipts::{MAX_PROCESS_RECEIPT_BYTES, ProcessReceipt, ReplayReceipts};
#[cfg(feature = "replay")]
pub use unit::{CallSite, OpaqueReasonCount, UnitKey, UnitKind, UnitRecord, UnitReplayStats};

#[cfg(feature = "replay")]
pub use region::{
    CacheValue, EntryContext, Journal, JournalEffect, OpaqueOperation, OpaqueReason, PropertyEdit,
    PropertyOrigin, RegionKey, RegionKind, RegionRecord, RegionState,
};
#[cfg(feature = "replay")]
pub use replay::{
    ConfigureSnapshot, ReplayApplyError, ReplayCodecError, ReplayMiss, ReplayMissReason,
    VerifiedConfigure, VerifiedRegion, verify_configure, verify_region,
};
#[cfg(feature = "replay")]
pub use trace::{
    JournalDigest, JournalFileStat, JournalInput, JournalStamp, PropertyKey, PropertyOwner,
    StateKey, StateLookup, TargetKey, VariableScope, directory_digest, file_digest, policy_digest,
};

/// A replay unit boundary (see `journal::unit`).
#[cfg_attr(not(feature = "replay"), allow(dead_code))]
pub(crate) enum UnitBoundary<'a> {
    /// A subdirectory listfile body with its directory-end deferred calls.
    Directory,
    /// An included listfile.
    Include(&'a [u8]),
    /// A user command call with its expanded arguments.
    Call(&'a std::sync::Arc<crate::UserCommand>, &'a [ExpandedArg]),
}

#[cfg(not(feature = "replay"))]
mod disabled {
    use wefti_expr::ExpandedArg;
    use wefti_model::DirId;
    use wefti_syntax::Argument;

    use super::UnitBoundary;
    use crate::code::{Code, SourceText};
    use crate::interp::BodyMode;
    use crate::{CmdResult, Cx, Interp, Registry, UserCommand};

    impl Cx<'_> {
        /// Start a setup span. No-op when the `replay` feature is disabled.
        #[inline(always)]
        pub fn begin_replay_setup(&mut self) {}

        /// End a setup span. No-op when the `replay` feature is disabled.
        #[inline(always)]
        pub fn end_replay_setup(&mut self, _ok: bool) {}

        /// End the setup span of `project()`. No-op when the `replay` feature is
        /// disabled.
        #[inline(always)]
        pub fn end_replay_project(&mut self, _ok: bool) {}

        /// Note a system or compiler determination. No-op when the `replay`
        /// feature is disabled.
        #[inline(always)]
        pub fn note_replay_determination(&mut self) {}
    }

    pub(crate) struct ForeachSaved;

    /// Scopes of a built-in command in a replay unit. Empty without the `replay`
    /// feature.
    pub(crate) struct UnitBuiltinScope;

    impl Registry {
        /// Mark the standard implementations that have a configure replay contract.
        /// No-op when the `replay` feature is disabled.
        #[inline(always)]
        pub fn mark_replay_commands(&mut self) {}
    }

    impl Interp {
        #[inline(always)]
        pub(crate) fn run_unit<R>(
            &mut self,
            _boundary: UnitBoundary<'_>,
            _replayed: R,
            body: impl FnOnce(&mut Self) -> (R, bool),
        ) -> R {
            body(self).0
        }

        #[inline(always)]
        pub(crate) fn mark_unit_opaque(&self, _reason: &'static str) {}

        #[inline(always)]
        pub(crate) fn note_unit_cache_read(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_cache_write(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_cache_access(&self) {}

        #[inline(always)]
        pub(crate) fn note_unit_command(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_target(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_global_property(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_test(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_define_before(&self, _lower: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_define(&self, _lower: &[u8], _user: &UserCommand, _renamed: bool) {}

        #[inline(always)]
        pub(crate) fn unit_tracks_variable_use(&self) -> bool {
            false
        }

        #[inline(always)]
        pub(crate) fn note_unit_variable_use(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_macro(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_listfile(&self, _file: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_unit_listfile_effect(&self, _file: &[u8]) {}

        #[inline(always)]
        pub(crate) fn unit_check_builtin(
            &self,
            _lower: &[u8],
            _args: &[ExpandedArg],
        ) -> UnitBuiltinScope {
            UnitBuiltinScope
        }

        #[inline(always)]
        pub(crate) fn unit_builtin_done(&self, _scope: UnitBuiltinScope) {}

        #[inline(always)]
        pub(crate) fn note_replay_source(&mut self, _abs: &[u8], _text: &SourceText) {}

        #[inline(always)]
        pub(crate) fn note_noop_listfile_read(&mut self, _abs: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_noop_listfile_parse(
            &mut self,
            _abs: &[u8],
            _text: &SourceText,
            _commands: Option<&[wefti_syntax::CommandInvocation]>,
        ) {
        }

        #[inline(always)]
        pub(crate) fn run_listfile_body(
            &mut self,
            code: &Code,
            _abs: &[u8],
            _directory: bool,
        ) -> CmdResult {
            self.run_code(code, 0, code.len(), BodyMode::File)
        }

        #[inline(always)]
        pub(crate) fn observe_replay_variable(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn observe_replay_variable_access(&self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn observe_replay_env(&mut self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn observe_replay_condition(&mut self, _args: &[ExpandedArg]) {}

        #[inline(always)]
        pub(crate) fn mark_replay_opaque(&mut self) {}

        #[inline(always)]
        pub(crate) fn note_replay_var_write(&mut self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_replay_cache_write(&mut self, _name: &[u8]) {}

        #[inline(always)]
        pub(crate) fn note_replay_defer(
            &mut self,
            _dir: DirId,
            _command: &[u8],
            _args: &[Argument],
        ) {
        }

        #[inline(always)]
        pub(crate) fn note_replay_expansion(
            &mut self,
            _lower: &[u8],
            _raw_args: &[Argument],
            _args: &[ExpandedArg],
        ) {
        }

        #[inline(always)]
        pub(crate) fn note_replay_executed_listfile(&mut self, _file: &[u8]) {}

        #[inline(always)]
        pub(crate) fn capture_replay_foreach_var(&self, _name: Option<&[u8]>) -> ForeachSaved {
            ForeachSaved
        }

        #[inline(always)]
        pub(crate) fn finish_replay_foreach_var(
            &mut self,
            _name: Option<&[u8]>,
            _before: ForeachSaved,
        ) {
        }
    }
}
