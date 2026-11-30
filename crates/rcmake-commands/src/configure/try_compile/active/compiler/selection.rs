// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use rcmake_base::BString;
use rcmake_eval::Cx;
use rcmake_host::Host;
use rcmake_store::{Digest, TraceMemo};

use super::super::super::plan::CachedEnv;
use super::{CompilerEvidence, SessionEvidence};

/// Process evidence for one probe source.
pub(in super::super) struct ProbeCompiler {
    pub(in super::super) verifier: Arc<CompilerEvidence>,
    pub(in super::super) identity: BTreeMap<BString, Digest>,
}

impl ProbeCompiler {
    /// Select a compiler with verified toolchain evidence.
    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn select(
        host: Arc<dyn Host>,
        cx: &mut Cx<'_>,
        session: &SessionEvidence,
        name: &[u8],
        memo: &Arc<TraceMemo>,
        external_source: Option<(PathBuf, Digest)>,
        probe_cwd: &Path,
        env: &CachedEnv,
    ) -> Option<Self> {
        let compiler = Arc::new(CompilerEvidence::new(
            host,
            cx,
            session,
            name,
            memo,
            external_source,
            probe_cwd,
            env,
        )?);
        if let Ok(mut reference) = session.reference.lock() {
            *reference = Some(Arc::clone(&compiler));
        }
        Some(Self {
            identity: compiler.identity(),
            verifier: compiler,
        })
    }

    /// Select a compiler for a shadow interpreter from cached evidence only.
    ///
    /// The selection runs no discovery or search process, samples no build tool,
    /// and changes no session evidence. It takes the platform and Ninja facts of
    /// the last foreground selection. Without cached evidence it returns `None`.
    pub(in super::super) fn select_cached(
        host: Arc<dyn Host>,
        cx: &Cx<'_>,
        session: &SessionEvidence,
        name: &[u8],
        memo: &Arc<TraceMemo>,
        external_source: Option<(PathBuf, Digest)>,
        env: &CachedEnv,
    ) -> Option<Self> {
        let reference = session.reference.lock().ok()?.clone()?;
        let compiler = CompilerEvidence::new_speculative(
            host,
            cx,
            session,
            name,
            memo,
            &reference,
            external_source,
            env,
        )?;
        Some(Self {
            identity: compiler.identity(),
            verifier: Arc::new(compiler),
        })
    }

    /// Select a compiler for a speculative probe without mutating foreground
    /// variable-access tracking or session caches.
    pub(in super::super) fn select_speculative(
        host: Arc<dyn Host>,
        cx: &Cx<'_>,
        session: &SessionEvidence,
        name: &[u8],
        memo: &Arc<TraceMemo>,
        reference: &CompilerEvidence,
        env: &CachedEnv,
    ) -> Option<Self> {
        let compiler =
            CompilerEvidence::new_speculative(host, cx, session, name, memo, reference, None, env)?;
        Some(Self {
            identity: compiler.identity(),
            verifier: Arc::new(compiler),
        })
    }
}
