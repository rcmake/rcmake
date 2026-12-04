//! Built-in CMake 4.5.1 commands, grouped by command family.

#![forbid(unsafe_code)]

use wefti_base::BString;
use wefti_eval::{CmdError, Cx, Registry};

pub use wefti_model::GeneratorKind;

mod active;
mod compat;
mod configure;
pub use configure::{
    ConfigureRuntime, ConfigureSelection, IdeProbeBackend, IdeProbeHook, IdeProbeRequest, vs,
    vs_msbuild,
};
#[cfg(all(feature = "native", any(unix, windows)))]
pub use configure::{compiler_reuse_warning, platform_queries::sysctl_path_warning};
mod custom;
mod dirs;
#[cfg(all(feature = "native", any(unix, windows)))]
mod fetch_observe;
mod file_path;
mod hermetic;
mod install;
mod instrumentation;
mod policy_misc;
pub use policy_misc::introspection::print_deferred_properties;
mod process_find;
mod string_math;
mod targets;
mod util;
mod vars_list;

#[cfg(test)]
mod registry_tests;
#[cfg(test)]
mod test_support;

/// Register all implemented built-in CMake 4.5.1 script commands into `registry`.
pub fn register_all(registry: &mut Registry) {
    vars_list::register(registry);
    string_math::register(registry);
    file_path::register(registry);
    #[cfg(all(feature = "native", any(unix, windows)))]
    registry.guard("file", fetch_observe::check_upload);
    process_find::register(registry);
    policy_misc::register(registry);
    targets::register(registry);
    dirs::register(registry);
    custom::register(registry);
    install::register(registry);
    configure::register(registry);
    instrumentation::register(registry);
    active::register(registry);
    compat::register(registry);
    registry.mark_replay_commands();
}

fn command_error(cx: &mut Cx<'_>, message: impl Into<BString>) -> CmdError {
    command_error_owned(cx, message.into())
}

#[cold]
#[inline(never)]
fn command_error_owned(cx: &mut Cx<'_>, message: BString) -> CmdError {
    cx.issue(
        wefti_diag::MessageKind::Error,
        wefti_diag::Effect::Fatal,
        None,
        message,
    );
    CmdError::Reported
}

fn author_warning(cx: &mut wefti_eval::Cx<'_>, message: impl Into<wefti_base::BString>) {
    cx.issue(
        wefti_diag::MessageKind::AuthorWarning,
        wefti_diag::Effect::None,
        Some(wefti_diag::DiagCategory::Author),
        message.into(),
    );
}

fn exit_with_error(cx: &mut wefti_eval::Cx<'_>, code: i32, message: &[u8]) -> wefti_eval::CmdError {
    let mut line = b"CMake Error: ".to_vec();
    line.extend_from_slice(message);
    line.push(b'\n');
    cx.host().write_out(wefti_host::Stream::Stderr, &line);
    cx.request_exit(code);
    wefti_eval::CmdError::Reported
}
