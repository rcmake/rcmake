//! Shared Xcode schemes and action settings.

use std::{fmt::Write as _, path::Path};

use rcmake_gen_common::GenError;
use rcmake_host::Host;
use rcmake_model::Target;

use crate::{
    file_name,
    object::Reference,
    settings::{on, strings},
    text,
    workspace::{XML, escape},
    write_file,
};

pub(crate) fn write(
    host: &dyn Host,
    project: &Path,
    target: &Target,
    reference: &Reference,
    product: &str,
    config: &str,
    upgrade: &str,
) -> Result<(), GenError> {
    let property = |key: &str| target.props.get(format!("XCODE_SCHEME_{key}").as_bytes());
    let cfg = |key| {
        escape(
            &property(key)
                .filter(|value| !value.is_empty())
                .map_or_else(|| config.to_owned(), |value| text(value)),
        )
    };
    let lldb = property("LLDB_INIT_FILE")
        .filter(|value| !value.is_empty())
        .map_or_else(String::new, |value| {
            format!(" customLLDBInitFile=\"{}\"", escape(&text(value)))
        });
    let container = escape(&project.to_string_lossy());
    let blueprint = escape(&reference.comment);
    let product = escape(product);
    let id = escape(&reference.id);
    let build_ref = format!(
        "<BuildableReference BuildableIdentifier=\"primary\" BlueprintIdentifier=\"{id}\" BuildableName=\"{product}\" BlueprintName=\"{blueprint}\" ReferencedContainer=\"container:{container}\"></BuildableReference>"
    );
    let mut out = format!(
        "{XML}<Scheme LastUpgradeVersion=\"{upgrade}\" version=\"1.3\">\n  <BuildAction parallelizeBuildables=\"YES\" buildImplicitDependencies=\"YES\">\n    <BuildActionEntries>\n      <BuildActionEntry buildForTesting=\"YES\" buildForRunning=\"YES\" buildForProfiling=\"YES\" buildForArchiving=\"YES\" buildForAnalyzing=\"YES\">\n        {build_ref}\n      </BuildActionEntry>\n    </BuildActionEntries>\n  </BuildAction>\n"
    );
    let test_config = cfg("TEST_CONFIGURATION");
    let launch_config = cfg("LAUNCH_CONFIGURATION");
    let _ = writeln!(
        out,
        "  <TestAction buildConfiguration=\"{test_config}\" selectedDebuggerIdentifier=\"Xcode.DebuggerFoundation.Debugger.LLDB\" selectedLauncherIdentifier=\"Xcode.DebuggerFoundation.Launcher.LLDB\" shouldUseLaunchSchemeArgsEnv=\"YES\"{lldb}>\n    <Testables></Testables>\n  </TestAction>"
    );
    let _ = write!(
        out,
        "  <LaunchAction buildConfiguration=\"{launch_config}\" selectedDebuggerIdentifier=\"Xcode.DebuggerFoundation.Debugger.LLDB\" selectedLauncherIdentifier=\"Xcode.DebuggerFoundation.Launcher.LLDB\""
    );
    let enabled = |prop| property(prop).is_some_and(|value| rcmake_base::truth::is_on(value));
    let asan = enabled("ADDRESS_SANITIZER");
    let tsan = !asan && enabled("THREAD_SANITIZER");
    let launch_style = if property("LAUNCH_MODE").is_some_and(|mode| mode == b"WAIT") {
        "1"
    } else {
        "0"
    };
    let document_versioning = if property("DEBUG_DOCUMENT_VERSIONING")
        .is_none_or(|value| rcmake_base::truth::is_on(value))
    {
        "YES"
    } else {
        "NO"
    };
    let _ = write!(
        out,
        " launchStyle=\"{launch_style}\" ignoresPersistentStateOnLaunch=\"NO\" debugDocumentVersioning=\"{document_versioning}\" debugServiceExtension=\"internal\" allowLocationSimulation=\"YES\""
    );
    for (prop, name) in [
        ("ADDRESS_SANITIZER", "enableAddressSanitizer"),
        (
            "ADDRESS_SANITIZER_USE_AFTER_RETURN",
            "enableASanStackUseAfterReturn",
        ),
        ("THREAD_SANITIZER_STOP", "stopOnEveryThreadSanitizerIssue"),
        ("UNDEFINED_BEHAVIOUR_SANITIZER", "enableUBSanitizer"),
        (
            "UNDEFINED_BEHAVIOUR_SANITIZER_STOP",
            "stopOnEveryUBSanitizerIssue",
        ),
        ("DISABLE_MAIN_THREAD_CHECKER", "disableMainThreadChecker"),
        (
            "MAIN_THREAD_CHECKER_STOP",
            "stopOnEveryMainThreadCheckerIssue",
        ),
        ("ENABLE_GPU_API_VALIDATION", "enableGPUValidationMode"),
        (
            "ENABLE_GPU_SHADER_VALIDATION",
            "enableGPUShaderValidationMode",
        ),
        ("DEBUG_AS_ROOT", "debugAsRoot"),
    ] {
        if property(prop).is_some() {
            let enabled = if on(target, format!("XCODE_SCHEME_{prop}").as_bytes()) {
                "YES"
            } else {
                "NO"
            };
            let _ = write!(out, " {name}=\"{enabled}\"");
        }
    }
    if tsan {
        out.push_str(" enableThreadSanitizer=\"YES\"");
    }
    out.push_str(&lldb);
    if let Some(value) = property("ENABLE_GPU_FRAME_CAPTURE_MODE") {
        let value = if value.eq_ignore_ascii_case(b"Metal") {
            "1".into()
        } else if value.eq_ignore_ascii_case(b"Disabled") {
            "3".into()
        } else {
            text(value)
        };
        let _ = write!(out, " enableGPUFrameCaptureMode=\"{}\"", escape(&value));
    }
    if let Some(path) = property("WORKING_DIRECTORY") {
        let _ = write!(
            out,
            " useCustomWorkingDirectory=\"YES\" customWorkingDirectory=\"{}\"",
            escape(&text(path))
        );
    } else {
        out.push_str(" useCustomWorkingDirectory=\"NO\"");
    }
    out.push_str(">\n");
    let runnable = if let Some(path) = property("EXECUTABLE").filter(|path| !path.is_empty()) {
        format!(
            "    <PathRunnable runnableDebuggingMode=\"0\" FilePath=\"{}\"></PathRunnable>\n",
            escape(&text(path))
        )
    } else if target.kind == rcmake_model::TargetKind::Executable {
        format!(
            "    <BuildableProductRunnable runnableDebuggingMode=\"0\">{build_ref}</BuildableProductRunnable>\n"
        )
    } else {
        String::new()
    };
    out.push_str(&runnable);
    if let Some(values) = property("ARGUMENTS") {
        out.push_str("    <CommandLineArguments>\n");
        for arg in strings(values) {
            let _ = writeln!(
                out,
                "      <CommandLineArgument argument=\"{}\" isEnabled=\"YES\"></CommandLineArgument>",
                escape(&arg)
            );
        }
        out.push_str("    </CommandLineArguments>\n");
    }
    let env = property("ENVIRONMENT").map_or_else(Vec::new, |value| strings(value));
    if !env.is_empty() {
        out.push_str("    <EnvironmentVariables>\n");
        for entry in env {
            let (key, value) = entry.split_once('=').unwrap_or((&entry, ""));
            let _ = writeln!(
                out,
                "      <EnvironmentVariable key=\"{}\" value=\"{}\" isEnabled=\"YES\"></EnvironmentVariable>",
                escape(key),
                escape(value)
            );
        }
        out.push_str("    </EnvironmentVariables>\n");
    }
    out.push_str("    <AdditionalOptions>\n");
    for (prop, key, value, allowed) in [
        ("MALLOC_SCRIBBLE", "MallocScribble", "", !tsan),
        ("MALLOC_GUARD_EDGES", "MallocGuardEdges", "", !tsan && !asan),
        (
            "GUARD_MALLOC",
            "DYLD_INSERT_LIBRARIES",
            "/usr/lib/libgmalloc.dylib",
            !tsan && !asan,
        ),
        ("ZOMBIE_OBJECTS", "NSZombieEnabled", "YES", true),
        ("MALLOC_STACK", "MallocStackLogging", "", !tsan && !asan),
        ("DYNAMIC_LINKER_API_USAGE", "DYLD_PRINT_APIS", "", true),
        ("DYNAMIC_LIBRARY_LOADS", "DYLD_PRINT_LIBRARIES", "", true),
    ] {
        if allowed && enabled(prop) {
            let _ = writeln!(
                out,
                "      <AdditionalOption key=\"{key}\" value=\"{value}\" isEnabled=\"YES\"></AdditionalOption>"
            );
        }
    }
    out.push_str("    </AdditionalOptions>\n");
    out.push_str("  </LaunchAction>\n");
    let default = escape(config);
    let _ = writeln!(
        out,
        "  <ProfileAction buildConfiguration=\"{launch_config}\" shouldUseLaunchSchemeArgsEnv=\"YES\">\n{runnable}  </ProfileAction>\n  <AnalyzeAction buildConfiguration=\"{default}\"></AnalyzeAction>\n  <ArchiveAction buildConfiguration=\"Release\" revealArchiveInOrganizer=\"YES\"></ArchiveAction>\n</Scheme>"
    );
    let name = text(&target.name);
    write_file(
        host,
        &project
            .join("xcshareddata/xcschemes")
            .join(format!("{}.xcscheme", file_name(&name)?)),
        &out,
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rcmake_diag::{Backtrace, PolicyMap};
    use rcmake_host::{Host, PureHost, ReadRange};
    use rcmake_model::{DirId, Target, TargetKind, TargetOrigin};

    use super::write;
    use crate::object::Reference;

    #[test]
    fn escapes_a_stored_target_guid() {
        let host = PureHost::default();
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        let reference = Reference {
            id: "a\"b<c>&d".into(),
            comment: "app".into(),
        };
        let project = Path::new("/build/P.xcodeproj");
        write(&host, project, &target, &reference, "app", "Debug", "1500")
            .expect("write the scheme");
        let scheme = host
            .read(
                Path::new("/build/P.xcodeproj/xcshareddata/xcschemes/app.xcscheme"),
                ReadRange::All { limit: 1 << 20 },
            )
            .expect("read the scheme");
        let scheme = String::from_utf8_lossy(&scheme);
        assert!(scheme.contains("BlueprintIdentifier=\"a&quot;b&lt;c&gt;&amp;d\""));
        assert!(!scheme.contains("a\"b"));
    }
}
