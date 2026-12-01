//! Generator expression host that reports the policies of a `file(GENERATE)` call.

use std::cell::Cell;

use wefti_diag::{
    DiagCategory, Diagnostic, Effect, Location, MessageKind, PolicyId, RenderOptions, render,
};
use wefti_host::{Host, Stream};

use wefti_base::{BString, Limits};
use wefti_genex::{
    ArtifactKind, ArtifactPart, ConfigId, EvalContext, GenexError, GenexHost, InterfaceView,
    TargetHandle,
};

/// Forward every query to `inner`, except the policies recorded at the call site.
///
/// CMake evaluates `file(GENERATE)` with the policies of the call, not with the
/// policies at the end of the directory.
pub(super) struct CallSitePolicies<'a> {
    pub(super) inner: &'a mut dyn GenexHost,
    pub(super) policies: &'a [(&'static [u8], bool)],
    pub(super) host: &'a dyn Host,
    pub(super) options: &'a RenderOptions,
    pub(super) suppress_warnings: bool,
    /// When set, any target query, policy warning, clock, or random call sets this
    /// flag instead of silently proceeding so `FileGenerateOnly` can fall back to
    /// full generation cleanly.
    pub(super) unsafe_for_partial: Option<&'a Cell<bool>>,
}

impl CallSitePolicies<'_> {
    fn mark_unsafe(&self) {
        if let Some(flag) = self.unsafe_for_partial {
            flag.set(true);
        }
    }
}

impl GenexHost for CallSitePolicies<'_> {
    fn find_target(&self, name: &[u8]) -> Option<TargetHandle> {
        self.mark_unsafe();
        self.inner.find_target(name)
    }

    fn find_target_in_context(&self, name: &[u8], ctx: &EvalContext) -> Option<TargetHandle> {
        self.mark_unsafe();
        self.inner.find_target_in_context(name, ctx)
    }

    fn target_name(&self, target: TargetHandle) -> BString {
        self.mark_unsafe();
        self.inner.target_name(target)
    }

    fn alias_property(&self, name: &[u8], property: &[u8], ctx: &EvalContext) -> Option<BString> {
        self.mark_unsafe();
        self.inner.alias_property(name, property, ctx)
    }

    fn source_property(
        &self,
        source: &[u8],
        scope: Option<(&[u8], &[u8])>,
        property: &[u8],
        ctx: &EvalContext,
    ) -> Result<BString, BString> {
        self.inner.source_property(source, scope, property, ctx)
    }

    fn source_exists(
        &self,
        source: &[u8],
        scope: Option<(&[u8], &[u8])>,
        ctx: &EvalContext,
    ) -> Result<bool, BString> {
        self.inner.source_exists(source, scope, ctx)
    }

    fn file_set_exists(&self, target: TargetHandle, name: &[u8]) -> bool {
        self.mark_unsafe();
        self.inner.file_set_exists(target, name)
    }

    fn file_set_property(
        &self,
        target: TargetHandle,
        name: &[u8],
        property: &[u8],
    ) -> Option<BString> {
        self.mark_unsafe();
        self.inner.file_set_property(target, name, property)
    }

    fn global_property(&self, name: &[u8]) -> Option<BString> {
        if name.starts_with(b"_WEFTI_") {
            self.mark_unsafe();
        }
        self.inner.global_property(name)
    }

    fn directory_property(
        &self,
        directory: &[u8],
        property: &[u8],
        ctx: &EvalContext,
    ) -> Result<Option<BString>, BString> {
        self.inner.directory_property(directory, property, ctx)
    }

    fn directory_policy(&self, policy: &[u8], ctx: &EvalContext) -> Option<bool> {
        self.policies
            .iter()
            .find(|(name, _)| *name == policy)
            .map(|(_, new)| *new)
            .or_else(|| self.inner.directory_policy(policy, ctx))
    }

    fn directory_policy_status(
        &self,
        policy: wefti_diag::PolicyId,
        ctx: &EvalContext,
    ) -> Option<wefti_diag::PolicyStatus> {
        self.inner.directory_policy_status(policy, ctx)
    }

    fn target_policy_status(
        &self,
        target: TargetHandle,
        policy: wefti_diag::PolicyId,
    ) -> Option<wefti_diag::PolicyStatus> {
        self.mark_unsafe();
        self.inner.target_policy_status(target, policy)
    }

    fn policy_warning(&mut self, policy: PolicyId, detail: &[u8], ctx: &EvalContext) {
        if self.suppress_warnings {
            return;
        }
        if let Some(flag) = self.unsafe_for_partial {
            flag.set(true);
            return;
        }
        let mut body: BString = policy.warning_text().into();
        if !detail.is_empty() {
            body.push(b'\n');
            body.extend_from_slice(detail);
        }
        let text = render(
            &Diagnostic {
                annotations: None,
                kind: MessageKind::AuthorWarning,
                effect: Effect::None,
                category: Some(DiagCategory::Policy),
                policy: Some(policy),
                location: Location::Backtrace(ctx.site.backtrace.clone()),
                body,
            },
            self.options,
        );
        self.host.write_out(Stream::Stderr, &text);
    }

    fn raw_property(&self, target: TargetHandle, name: &[u8]) -> Option<BString> {
        self.mark_unsafe();
        self.inner.raw_property(target, name)
    }

    fn scalar_property(
        &mut self,
        target: TargetHandle,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<InterfaceView, GenexError> {
        self.mark_unsafe();
        self.inner.scalar_property(target, name, ctx)
    }

    fn transitive_property(
        &mut self,
        target: TargetHandle,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<InterfaceView, GenexError> {
        self.mark_unsafe();
        self.inner.transitive_property(target, name, ctx)
    }

    fn artifact(
        &self,
        target: TargetHandle,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Option<BString> {
        self.mark_unsafe();
        self.inner.artifact(target, kind, part, config)
    }

    fn checked_artifact(
        &self,
        target: TargetHandle,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Result<Option<BString>, GenexError> {
        self.mark_unsafe();
        self.inner.checked_artifact(target, kind, part, config)
    }

    fn link_closure(
        &mut self,
        target: TargetHandle,
        ctx: &EvalContext,
    ) -> Result<Vec<TargetHandle>, GenexError> {
        self.mark_unsafe();
        self.inner.link_closure(target, ctx)
    }

    fn definition(&self, name: &[u8]) -> Option<BString> {
        self.inner.definition(name)
    }

    fn language_enabled(&self, language: &[u8]) -> Option<bool> {
        self.inner.language_enabled(language)
    }

    fn imported_config_matches(
        &self,
        target: TargetHandle,
        head: Option<TargetHandle>,
        consumer: &ConfigId,
    ) -> Option<Vec<BString>> {
        self.mark_unsafe();
        self.inner.imported_config_matches(target, head, consumer)
    }

    fn target_policy(&self, target: TargetHandle, policy: &[u8]) -> Option<bool> {
        self.mark_unsafe();
        self.inner.target_policy(target, policy)
    }

    fn target_objects(
        &self,
        target: TargetHandle,
        config: &ConfigId,
        sources: Option<&[u8]>,
    ) -> Option<BString> {
        self.mark_unsafe();
        self.inner.target_objects(target, config, sources)
    }

    fn target_intermediate_directory(
        &self,
        target: TargetHandle,
        config: &ConfigId,
    ) -> Option<BString> {
        self.mark_unsafe();
        self.inner.target_intermediate_directory(target, config)
    }

    fn artifact_base_name_without_postfix(
        &self,
        target: TargetHandle,
        kind: ArtifactKind,
        config: &ConfigId,
    ) -> Option<BString> {
        self.mark_unsafe();
        self.inner
            .artifact_base_name_without_postfix(target, kind, config)
    }

    fn is_device_link(&self, ctx: &EvalContext) -> bool {
        self.mark_unsafe();
        self.inner.is_device_link(ctx)
    }

    fn install_prefix(&self, ctx: &EvalContext) -> Option<BString> {
        self.inner.install_prefix(ctx)
    }

    fn timestamp(&self, format: Option<&[u8]>, utc: bool) -> Option<BString> {
        self.mark_unsafe();
        self.inner.timestamp(format, utc)
    }

    fn random_seed(&self) -> Option<u64> {
        self.mark_unsafe();
        self.inner.random_seed()
    }

    fn limits(&self) -> Limits {
        self.inner.limits()
    }
}

#[cfg(test)]
mod tests {
    use wefti_diag::{PolicyStatus, RenderOptions};
    use wefti_host::{PureHost, Stream};

    use super::*;

    /// One executable whose PDB base name is `app_pdb`. The directory leaves
    /// CMP0202 unset, and the target records `target_status`.
    struct PdbHost {
        target_status: PolicyStatus,
    }

    impl GenexHost for PdbHost {
        fn find_target(&self, name: &[u8]) -> Option<TargetHandle> {
            (name == b"app").then_some(TargetHandle(1))
        }
        fn target_name(&self, _target: TargetHandle) -> BString {
            "app".into()
        }
        fn raw_property(&self, _target: TargetHandle, name: &[u8]) -> Option<BString> {
            match name {
                b"TYPE" => Some("EXECUTABLE".into()),
                b"LINKER_LANGUAGE" => Some("C".into()),
                _ => None,
            }
        }
        fn transitive_property(
            &mut self,
            _target: TargetHandle,
            _name: &[u8],
            _ctx: &EvalContext,
        ) -> Result<InterfaceView, GenexError> {
            Ok(InterfaceView::default())
        }
        fn artifact(
            &self,
            _target: TargetHandle,
            kind: ArtifactKind,
            part: ArtifactPart,
            _config: &ConfigId,
        ) -> Option<BString> {
            (kind == ArtifactKind::PdbFile && part == ArtifactPart::BaseName)
                .then(|| "app_pdb".into())
        }
        fn link_closure(
            &mut self,
            _target: TargetHandle,
            _ctx: &EvalContext,
        ) -> Result<Vec<TargetHandle>, GenexError> {
            Ok(Vec::new())
        }
        fn definition(&self, name: &[u8]) -> Option<BString> {
            (name == b"CMAKE_C_LINKER_SUPPORTS_PDB").then(|| "1".into())
        }
        fn target_policy_status(
            &self,
            _target: TargetHandle,
            policy: PolicyId,
        ) -> Option<PolicyStatus> {
            (policy == PolicyId::new(202)).then_some(self.target_status)
        }
        fn directory_policy_status(
            &self,
            policy: PolicyId,
            _ctx: &EvalContext,
        ) -> Option<PolicyStatus> {
            (policy == PolicyId::new(202)).then_some(PolicyStatus::Warn)
        }
    }

    fn stderr_of(target_status: PolicyStatus) -> Result<String, Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let mut inner = PdbHost { target_status };
        let options = RenderOptions::default();
        let mut call_site = CallSitePolicies {
            inner: &mut inner,
            policies: &[],
            host: &host,
            options: &options,
            suppress_warnings: false,
            unsafe_for_partial: None,
        };
        let expression = wefti_genex::parse(b"$<TARGET_PDB_FILE_BASE_NAME:app,POSTFIX:INCLUDE>")?;
        let ctx = EvalContext {
            site: wefti_genex::EvalSite {
                backtrace: wefti_diag::Backtrace::default().push(wefti_diag::Frame {
                    file: b"/src/CMakeLists.txt".as_slice().into(),
                    line: 7,
                    name: Some(b"file".as_slice().into()),
                    kind: wefti_diag::FrameKind::Command,
                }),
                property: None,
            },
            ..EvalContext::default()
        };
        let (value, _) = wefti_genex::evaluate(&expression, &ctx, &mut call_site)?;
        assert_eq!(value, "app_pdb");
        Ok(host.stream_bytes(Stream::Stderr).to_string())
    }

    #[test]
    fn cmp0202_postfix_warning_follows_the_target_policy_with_one_blank_line()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            stderr_of(PolicyStatus::New)?,
            "",
            "a NEW target never warns"
        );

        let warned = stderr_of(PolicyStatus::Warn)?;
        assert_eq!(
            warned.matches("Policy CMP0202 is not set").count(),
            1,
            "{warned}"
        );
        assert!(
            warned.contains(
                "suppress this warning.\n\n  \"POSTFIX\" option is recognized only when the policy is set to NEW."
            ),
            "{warned}"
        );
        assert!(!warned.contains("warning.\n\n\n"), "{warned}");
        Ok(())
    }
}
