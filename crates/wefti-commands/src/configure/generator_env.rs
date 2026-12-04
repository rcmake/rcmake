use std::time::Duration;

use wefti_base::BString;
use wefti_eval::{CmdError, Cx};
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, ReadRange, RunRequest, path,
};
use wefti_model::{
    CacheType, GeneratorKind, GeneratorSpec, GeneratorSpecError, ParsedToolset, SpecField,
    VsVersion, XcodeBuildSystem, XcodeVersion,
};

use super::enable_language::add_cache;

const TOOLSET: &[u8] = b"CMAKE_GENERATOR_TOOLSET";
const PLATFORM: &[u8] = b"CMAKE_GENERATOR_PLATFORM";
const INSTANCE: &[u8] = b"CMAKE_GENERATOR_INSTANCE";
const CONFIGURATIONS: &[u8] = b"CMAKE_CONFIGURATION_TYPES";
const XCODE_VERSION_PROBE: &[u8] = b"_WEFTI_XCODE_VERSION_PROBE";

/// `cmMakefile::InitCMAKE_CONFIGURATION_TYPES` for `Ninja Multi-Config`. The
/// `CMAKE_CONFIGURATION_TYPES` environment variable selects the initial value outside
/// `try_compile()`.
fn init_configuration_types(cx: &mut Cx<'_>, generator: GeneratorKind) {
    if cx.var_defined(CONFIGURATIONS) {
        return;
    }
    let in_try_compile = cx
        .global()
        .props
        .get(b"IN_TRY_COMPILE")
        .is_some_and(|value| wefti_base::truth::is_on(value));
    let value = cx
        .host()
        .env_get(CONFIGURATIONS)
        .filter(|_| !in_try_compile)
        .unwrap_or_else(|| generator.default_configuration_types().join(";").into());
    add_cache(
        cx,
        CONFIGURATIONS,
        value,
        CacheType::String,
        "Semicolon separated list of supported configuration types, only supports Debug, Release, MinSizeRel, and RelWithDebInfo, anything else will be ignored.",
    );
}

/// Set the IDE generator variables before the language bootstrap runs.
pub(super) fn initialize(cx: &mut Cx<'_>, generator: GeneratorKind) -> Result<(), CmdError> {
    if generator == GeneratorKind::NinjaMultiConfig {
        init_configuration_types(cx, generator);
    }
    if !generator.is_ide() {
        return Ok(());
    }

    let mut spec = cx.project().generator_spec.clone();
    // The CLI applies cache edits after it loads the raw generator options.
    if let Some(entry) = cx.cache().get(INSTANCE) {
        spec.instance.clone_from(&entry.value);
    }
    if let GeneratorKind::VisualStudio(version) = generator {
        validate_vs_instance(version, &spec.instance)
            .map_err(|message| crate::command_error(cx, message))?;
    }
    let xcode = (generator == GeneratorKind::Xcode)
        .then(|| xcode_version(cx))
        .flatten();
    let spec = GeneratorSpec::parse(
        generator,
        &spec.toolset,
        &spec.platform,
        &spec.instance,
        xcode.as_ref(),
    )
    .map_err(|error| crate::command_error(cx, error.to_string()))?;
    let mut spec = spec;
    // `cmGlobalVisualStudioVersionedGenerator::SetGeneratorInstance` saves the
    // selected instance in the cache. Without an instance, CMake fails with
    // "could not find any instance of Visual Studio". The cross tests on a
    // host without Visual Studio keep an empty instance and continue.
    if let GeneratorKind::VisualStudio(version) = generator
        && spec.instance.is_empty()
        && let Some((location, _)) = select_vs_instance(cx.host(), version)
    {
        spec.instance = location;
    }

    for (key, value, help) in [
        (TOOLSET, &spec.toolset, "Name of generator toolset."),
        (PLATFORM, &spec.platform, "Name of generator platform."),
        (INSTANCE, &spec.instance, "Generator instance identifier."),
    ] {
        add_cache(cx, key, value.clone(), CacheType::Internal, help);
    }
    if !cx.var_defined(CONFIGURATIONS) {
        add_cache(
            cx,
            CONFIGURATIONS,
            generator.default_configuration_types().join(";").into(),
            CacheType::String,
            "Available build configurations.",
        );
    }

    match (generator, &spec.parsed) {
        (
            _,
            ParsedToolset::Xcode {
                toolset,
                build_system,
            },
        ) => {
            let default = xcode
                .as_ref()
                .map_or(XcodeBuildSystem::Twelve, XcodeBuildSystem::default_for);
            cx.set_var(b"XCODE", "1".into());
            cx.set_var(
                b"XCODE_VERSION",
                xcode.map(|version| version.text).unwrap_or_default(),
            );
            cx.set_var(
                b"CMAKE_XCODE_BUILD_SYSTEM",
                build_system
                    .clone()
                    .unwrap_or_else(|| default.as_str().into()),
            );
            if let Some(toolset) = toolset {
                cx.set_var(b"CMAKE_XCODE_PLATFORM_TOOLSET", toolset.clone());
            }
            // `cmGlobalXCodeGenerator::FindMakeProgram` finds its build tool
            // directly and sets a normal variable, not a cache entry.
            if cx
                .var(b"CMAKE_MAKE_PROGRAM")
                .is_none_or(|v| wefti_base::truth::is_off(&v))
            {
                let xcodebuild = find_xcodebuild(cx).unwrap_or_else(|| "xcodebuild".into());
                cx.set_var(b"CMAKE_MAKE_PROGRAM", xcodebuild);
            }
        }
        (GeneratorKind::VisualStudio(version), ParsedToolset::Vs(toolset)) => {
            let (default_platform, default_host) = match cx.host().system().machine.as_slice() {
                b"arm64" | b"aarch64" | b"ARM64" => ("ARM64", "ARM64"),
                b"x86_64" | b"AMD64" | b"amd64" | b"x64" => ("x64", "x64"),
                _ => ("Win32", "x86"),
            };
            let platform = spec
                .parsed_platform
                .as_ref()
                .and_then(|platform| platform.name.clone())
                .unwrap_or_else(|| default_platform.into());
            cx.set_var(b"MSVC_IDE", "1".into());
            cx.set_var(b"CMAKE_VS_PLATFORM_NAME_DEFAULT", default_platform.into());
            // `cmGlobalVisualStudio8Generator::AddPlatformDefinitions` sets a
            // normal variable only. `--build` parses `CMAKE_GENERATOR_PLATFORM`.
            cx.set_var(b"CMAKE_VS_PLATFORM_NAME", platform);
            cx.set_var(
                b"CMAKE_VS_PLATFORM_TOOLSET",
                toolset
                    .name
                    .clone()
                    .unwrap_or_else(|| version.default_toolset().into()),
            );
            cx.set_var(
                b"CMAKE_VS_PLATFORM_TOOLSET_HOST_ARCHITECTURE",
                toolset.host.clone().unwrap_or_else(|| default_host.into()),
            );
            if let Some(vctargets) = &toolset.vctargets
                && !vctargets.is_empty()
            {
                let normalized: Vec<u8> = vctargets
                    .iter()
                    .map(|&byte| if byte == b'/' { b'\\' } else { byte })
                    .collect();
                cx.set_var(
                    b"CMAKE_VS_PLATFORM_TOOLSET_VCTARGETS_CUSTOM_DIR",
                    normalized.into(),
                );
            }
            if !cx.var_defined(b"CMAKE_VS_TARGET_FRAMEWORK_VERSION")
                && matches!(version, VsVersion::Vs17 | VsVersion::Vs18)
            {
                cx.set_var(b"CMAKE_VS_TARGET_FRAMEWORK_VERSION", "v4.7.2".into());
            }
        }
        _ => {}
    }
    cx.project().generator_spec = spec;
    Ok(())
}

/// `cmGlobalVisualStudioGenerator::FindMakeProgram`: Visual Studio finds its
/// build tool directly, so `CMAKE_MAKE_PROGRAM` is a normal variable, not a
/// cache entry.
pub(super) fn configure_msbuild(cx: &mut Cx<'_>, version: VsVersion) {
    let program = b"CMAKE_MAKE_PROGRAM";
    let mut selected = cx.var_or_empty(program);
    if wefti_base::truth::is_off(&selected) {
        let instance = cx.project().generator_spec.instance.clone();
        let Some(discovered) = find_msbuild(cx.host(), version, &instance) else {
            return;
        };
        selected = discovered;
        cx.set_var(program, selected.clone());
    }
    cx.set_var(b"CMAKE_VS_MSBUILD_COMMAND", selected);
}

/// `cmGlobalVisualStudioVersionedGenerator::FindMSBuildCommand` for the
/// generator instance specification `instance`
/// (`CMAKE_GENERATOR_INSTANCE`).
///
/// `cmake --build` calls this function because a Visual Studio configure does
/// not cache `CMAKE_MAKE_PROGRAM`. The result is `MSBuild.exe` when no
/// installed MSBuild is found.
#[must_use]
pub fn vs_msbuild(host: &dyn Host, version: VsVersion, instance: &[u8]) -> BString {
    find_msbuild(host, version, instance).unwrap_or_else(|| "MSBuild.exe".into())
}

fn find_msbuild(host: &dyn Host, version: VsVersion, instance: &[u8]) -> Option<BString> {
    let is_file = |candidate: &std::path::Path| {
        host.metadata(candidate, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    };
    let from_install = |dir: &[u8]| {
        let directory = path::to_native(dir).join("MSBuild");
        let native: &[&str] = match host.system().machine.as_slice() {
            b"ARM64" | b"arm64" | b"aarch64" => &[
                "Current/Bin/arm64/MSBuild.exe",
                "Current/Bin/amd64/MSBuild.exe",
            ],
            b"x86_64" | b"AMD64" | b"amd64" | b"x64" => &["Current/Bin/amd64/MSBuild.exe"],
            _ => &[],
        };
        native
            .iter()
            .copied()
            .chain(["Current/Bin/MSBuild.exe", "15.0/Bin/MSBuild.exe"])
            .map(|suffix| directory.join(suffix))
            .find(|candidate| is_file(candidate))
            .map(|file| path::from_native_cmake(&file))
    };
    if let Some(dir) = instance
        .split(|&byte| byte == b',')
        .next()
        .filter(|dir| !dir.is_empty() && !dir.contains(&b'='))
    {
        return from_install(dir);
    }
    let build = instance
        .split(|&byte| byte == b',')
        .find_map(|field| field.strip_prefix(b"version="))
        .filter(|build| !build.is_empty());
    if let Some(found) = find_installed_msbuild(host, version, build, from_install) {
        return Some(found);
    }
    if build.is_some() {
        return None;
    }
    let windows = cfg!(windows) || host.system().sysname.starts_with(b"Windows");
    if let Some(paths) = host.env_get(b"PATH") {
        let delimiter = if windows { b';' } else { b':' };
        for dir in paths
            .split(|&byte| byte == delimiter)
            .filter(|dir| !dir.is_empty())
        {
            let candidate = host
                .initial_cwd()
                .join(path::to_native(dir))
                .join("MSBuild.exe");
            if is_file(&candidate) {
                return Some(path::from_native_cmake(&candidate));
            }
        }
    }
    None
}

fn find_installed_msbuild(
    host: &dyn Host,
    version: VsVersion,
    build: Option<&[u8]>,
    from_install: impl Fn(&[u8]) -> Option<BString>,
) -> Option<BString> {
    let installer = host
        .env_get(b"ProgramFiles(x86)")
        .filter(|dir| !dir.is_empty())?;
    let locator = path::to_native(&installer).join("Microsoft Visual Studio/Installer/vswhere.exe");
    if !host
        .metadata(&locator, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
    {
        return None;
    }
    let range = match version {
        VsVersion::Vs17 => "[17.0,18.0)",
        VsVersion::Vs18 => "[18.0,19.0)",
    };
    let range = build.map_or_else(
        || range.into(),
        |build| [b"[".as_slice(), build, b",", build, b"]"].concat().into(),
    );
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: path::from_native(&locator),
            args: vec![
                "-latest".into(),
                "-products".into(),
                "*".into(),
                "-version".into(),
                range,
                "-requires".into(),
                "Microsoft.Component.MSBuild".into(),
                "-property".into(),
                "installationPath".into(),
                "-utf8".into(),
            ],
        }],
        cwd: host.initial_cwd(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(Duration::from_secs(5)),
        tee: false,
        default_error_mode: false,
    };
    let output = host.run_bounded(&request, 64 * 1024).ok()?;
    if output.results != [ProcessResult::Exited(0)] {
        return None;
    }
    output.stdout.split(|&byte| byte == b'\n').find_map(|line| {
        let dir = line
            .trim_ascii()
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(line.trim_ascii());
        (!dir.is_empty()).then(|| from_install(dir)).flatten()
    })
}

const WIN10_SDK_COMPONENT: &[u8] = b"Microsoft.VisualStudio.Component.Windows10SDK";
const WIN11_SDK_COMPONENT: &[u8] = b"Microsoft.VisualStudio.Component.Windows11SDK";
const WIN81_SDK_COMPONENT: &[u8] = b"Microsoft.VisualStudio.Component.Windows81SDK";

/// One Visual Studio instance from the installer, with its Windows SDK flags.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VsInstance {
    /// Installation root directory (`installationPath`).
    pub location: BString,
    /// Full installation version string (`installationVersion`).
    pub version: BString,
    /// Whether a Windows 10 or 11 SDK component is installed.
    pub win10_sdk: bool,
    /// Whether a Windows 8.1 SDK component is installed.
    pub win81_sdk: bool,
}

/// `cmVSSetupAPIHelper::EnumerateAndChooseVSInstance` when no instance is
/// specified. The result is the installation location and the
/// `installationVersion` of the selected instance.
///
/// 1. An Enterprise WDK environment (`EnterpriseWDK=True` and
///    `DisableRegistryUse=True`) selects `VSINSTALLDIR` as it is.
/// 2. Otherwise `vswhere` lists the instances. An instance must have the major
///    version of the generator and an installed VC toolset.
/// 3. An instance whose `Common7/Tools` directory is the
///    `VS<major>0COMNTOOLS` directory is selected first.
/// 4. Otherwise `cmVSSetupAPIHelper::ChooseVSInstance` prefers a Windows 10 or
///    11 SDK, then a Windows 8.1 SDK, then the highest version (string order).
pub fn select_vs_instance(host: &dyn Host, version: VsVersion) -> Option<(BString, BString)> {
    let major = match version {
        VsVersion::Vs17 => "17",
        VsVersion::Vs18 => "18",
    };
    if ewdk_enabled(host) {
        let build = host
            .env_get(b"VisualStudioVersion")
            .filter(|value| !value.is_empty())?;
        let location = host
            .env_get(b"VSINSTALLDIR")
            .filter(|value| !value.is_empty())?;
        return has_vc_toolset(host, &location).then_some((location, build));
    }
    let hint = host
        .env_get(format!("VS{major}0COMNTOOLS").as_bytes())
        .filter(|value| !value.is_empty())
        .map(|value| unix_slashes(&value));
    let windows = cfg!(windows) || host.system().sysname.starts_with(b"Windows");
    let same_path = |left: &[u8], right: &[u8]| {
        if windows {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let want = format!("{major}.");
    let mut candidates = Vec::new();
    for instance in vswhere_instances(host) {
        if !instance.version.starts_with(want.as_bytes())
            || !has_vc_toolset(host, &instance.location)
        {
            continue;
        }
        if let Some(hint) = &hint {
            let tools = [instance.location.as_slice(), b"/Common7/Tools"].concat();
            if same_path(&tools, hint) {
                return Some((instance.location, instance.version));
            }
        }
        candidates.push(instance);
    }
    let chosen = candidates.into_iter().reduce(|chosen, current| {
        let better = if chosen.win10_sdk != current.win10_sdk {
            current.win10_sdk
        } else if chosen.win81_sdk != current.win81_sdk {
            !current.win10_sdk && current.win81_sdk
        } else {
            chosen.version < current.version
        };
        if better { current } else { chosen }
    })?;
    Some((chosen.location, chosen.version))
}

/// `cmVSSetupAPIHelper::IsEWDKEnabled`.
fn ewdk_enabled(host: &dyn Host) -> bool {
    let is_true = |key: &[u8]| {
        host.env_get(key)
            .is_some_and(|value| value.eq_ignore_ascii_case(b"True"))
    };
    is_true(b"EnterpriseWDK") && is_true(b"DisableRegistryUse")
}

/// `LoadVSInstanceVCToolsetVersion`: the default VC toolset version file names
/// an existing `VC/Tools/MSVC/<version>` directory.
fn has_vc_toolset(host: &dyn Host, location: &[u8]) -> bool {
    let root = path::to_native(location);
    let Ok(text) = host.read(
        &root.join("VC/Auxiliary/Build/Microsoft.VCToolsVersion.default.txt"),
        ReadRange::All { limit: 4096 },
    ) else {
        return false;
    };
    let line = text.split(|&byte| byte == b'\n').next().unwrap_or_default();
    let toolset = line.trim_ascii();
    !toolset.is_empty()
        && host
            .metadata(
                &root.join("VC/Tools/MSVC").join(path::to_native(toolset)),
                Follow::Yes,
            )
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
}

/// The instances that `vswhere` reports, in its order. The arguments list the
/// same instances as the Visual Studio Setup COM interface: all products,
/// prerelease versions, and the installed packages.
pub fn vswhere_instances(host: &dyn Host) -> Vec<VsInstance> {
    // `FindVsWhereCommand`.
    let locator = [b"ProgramFiles(x86)".as_slice(), b"ProgramFiles"]
        .into_iter()
        .filter_map(|key| host.env_get(key))
        .map(|dir| path::to_native(&dir).join("Microsoft Visual Studio/Installer/vswhere.exe"))
        .find(|candidate| {
            host.metadata(candidate, Follow::Yes)
                .is_ok_and(|meta| meta.kind == FileKind::File)
        })
        .map_or_else(|| "vswhere.exe".into(), |file| path::from_native(&file));
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: locator,
            args: [
                "-products",
                "*",
                "-prerelease",
                "-include",
                "packages",
                "-format",
                "json",
                "-utf8",
            ]
            .into_iter()
            .map(BString::from)
            .collect(),
        }],
        cwd: host.initial_cwd(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(Duration::from_secs(10)),
        tee: false,
        default_error_mode: false,
    };
    let Ok(output) = host.run_bounded(&request, 32 * 1024 * 1024) else {
        return Vec::new();
    };
    let text = output
        .stdout
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(&output.stdout);
    let Ok(json) = wefti_json::parse(text, &wefti_json::ReadOptions::default()) else {
        return Vec::new();
    };
    let field = |item: &wefti_json::Value, key: &str| {
        item.get(key)
            .and_then(wefti_json::Value::as_str)
            .map(BString::from)
            .unwrap_or_default()
    };
    json.as_array()
        .unwrap_or_default()
        .iter()
        .map(|item| {
            let mut instance = VsInstance {
                location: unix_slashes(&field(item, "installationPath")),
                version: field(item, "installationVersion"),
                win10_sdk: false,
                win81_sdk: false,
            };
            // `cmVSSetupAPIHelper::CheckInstalledComponent`.
            for package in item
                .get("packages")
                .and_then(wefti_json::Value::as_array)
                .unwrap_or_default()
            {
                if field(package, "type") != "Component" {
                    continue;
                }
                let id = field(package, "id");
                if id.starts_with(WIN10_SDK_COMPONENT) || id.starts_with(WIN11_SDK_COMPONENT) {
                    instance.win10_sdk = true;
                }
                if id == WIN81_SDK_COMPONENT {
                    instance.win81_sdk = true;
                }
            }
            instance
        })
        .collect()
}

fn find_xcodebuild(cx: &Cx<'_>) -> Option<BString> {
    let host = cx.host();
    if let Some(path_env) = host.env_get(b"PATH") {
        let sep = if cfg!(windows) { b';' } else { b':' };
        for dir in path_env.split(|&b| b == sep) {
            if dir.is_empty() {
                continue;
            }
            let candidate = wefti_host::path::to_native(dir).join("xcodebuild");
            if host
                .metadata(&candidate, wefti_host::Follow::Yes)
                .is_ok_and(|meta| meta.kind == wefti_host::FileKind::File)
            {
                return Some(wefti_host::path::from_native(&candidate));
            }
        }
    }
    let fallback = std::path::Path::new("/usr/bin/xcodebuild");
    if host
        .metadata(fallback, wefti_host::Follow::Yes)
        .is_ok_and(|meta| meta.kind == wefti_host::FileKind::File)
    {
        return Some(wefti_host::path::from_native(fallback));
    }
    None
}

fn xcode_version(cx: &mut Cx<'_>) -> Option<XcodeVersion> {
    if let Some(version) = cx.global().props.get(XCODE_VERSION_PROBE) {
        return (!version.is_empty()).then(|| XcodeVersion::parse(version));
    }
    let host = cx.host();
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: "xcodebuild".into(),
            args: vec!["-version".into()],
        }],
        cwd: cx.current_source_dir(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(Duration::from_secs(5)),
        tee: false,
        default_error_mode: false,
    };
    let version = host
        .run(&request, &mut |_, _| {})
        .ok()
        .filter(|result| result.results == [ProcessResult::Exited(0)])
        .and_then(|result| {
            result.stdout.split(|&byte| byte == b'\n').find_map(|line| {
                let version = line.strip_prefix(b"Xcode ")?.trim_ascii();
                version
                    .first()?
                    .is_ascii_digit()
                    .then(|| BString::from(version))
            })
        })
        .unwrap_or_default();
    let parsed = (!version.is_empty()).then(|| XcodeVersion::parse(&version));
    cx.global().props.set(XCODE_VERSION_PROBE.into(), version);
    parsed
}

// The shared parser checks whether the generator accepts an instance. Check
// the Visual Studio field syntax before it checks the platform and toolset.
fn validate_vs_instance(version: VsVersion, spec: &[u8]) -> Result<(), String> {
    let generator = GeneratorKind::VisualStudio(version);
    let field = SpecField::Instance;
    let mut items = spec
        .split(|&byte| byte == b',')
        .filter(|item| !item.is_empty())
        .peekable();
    if items.peek().is_some_and(|item| !item.contains(&b'=')) {
        items.next();
    }

    let mut build_version = None;
    for item in items {
        let mut pair = item.splitn(2, |&byte| byte == b'=');
        match (pair.next(), pair.next()) {
            (Some(b"version"), Some(value)) if build_version.is_none() => {
                build_version = Some(value);
            }
            (Some(b"version"), Some(_)) => {
                return Err(GeneratorSpecError::DuplicateKey {
                    generator,
                    field,
                    spec: spec.into(),
                    key: "version".into(),
                }
                .to_string());
            }
            (_, Some(_)) => {
                return Err(GeneratorSpecError::InvalidField {
                    generator,
                    field,
                    spec: spec.into(),
                    item: item.into(),
                }
                .to_string());
            }
            (_, None) => {
                return Err(GeneratorSpecError::FieldWithoutEquals {
                    generator,
                    field,
                    spec: spec.into(),
                }
                .to_string());
            }
        }
    }

    if let Some(value) = build_version.filter(|value| !value.is_empty()) {
        let major = match version {
            VsVersion::Vs17 => "17",
            VsVersion::Vs18 => "18",
        };
        let mut parts = value.split(|&byte| byte == b'.');
        let valid = parts.next() == Some(major.as_bytes())
            && parts.clone().count() == 3
            && parts.all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit));
        if !valid {
            let spec = String::from_utf8_lossy(spec);
            return Err(format!(
                "Generator\n  {}\ngiven instance specification\n  {spec}\n\
                 but the version field is not 4 integer components starting in {major}.",
                generator.name()
            ));
        }
    }
    Ok(())
}

const KITS_ROOTS: &[u8] = b"SOFTWARE\\Microsoft\\Windows Kits\\Installed Roots";
const SDK_VERSION: &[u8] = b"CMAKE_VS_WINDOWS_TARGET_PLATFORM_VERSION";
const SDK_MAXIMUM: &[u8] = b"CMAKE_VS_WINDOWS_TARGET_PLATFORM_VERSION_MAXIMUM";
const CMP0149: wefti_diag::PolicyId = wefti_diag::PolicyId::new(149);

/// `cmGlobalVisualStudio10Generator::InitializePlatform` and
/// `cmGlobalVisualStudio14Generator::InitializePlatformWindows`: select the
/// Windows SDK of a Visual Studio generator after `CMakeSystem.cmake` loads.
///
/// The selection sets `CMAKE_VS_WINDOWS_TARGET_PLATFORM_VERSION`. Only the
/// `Windows` and `WindowsStore` systems select an SDK. Another system does not
/// accept a `version=` field.
pub(super) fn select_windows_sdk(cx: &mut Cx<'_>, version: VsVersion) -> Result<(), CmdError> {
    let system = cx.var_or_empty(b"CMAKE_SYSTEM_NAME");
    let system_version = cx.var_or_empty(b"CMAKE_SYSTEM_VERSION");
    let requested = cx
        .project()
        .generator_spec
        .parsed_platform
        .as_ref()
        .and_then(|platform| platform.version.clone());
    let name = GeneratorKind::VisualStudio(version).name();
    if system != "Windows" && system != "WindowsStore" {
        // `VerifyNoGeneratorPlatformVersion`.
        if let Some(requested) = requested.filter(|_| !system.is_empty()) {
            let message = format!(
                "Generator\n  {name}\ngiven platform specification containing a\n  \
                 version={}\nfield.  The version field is not supported when targeting\n  \
                 {} {}\n",
                String::from_utf8_lossy(&requested),
                String::from_utf8_lossy(&system),
                String::from_utf8_lossy(&system_version),
            );
            return Err(crate::command_error(cx, message));
        }
        return Ok(());
    }
    // An explicit `version=` field selects the SDK before the system version.
    if let Some(requested) = requested {
        let message = match requested.as_slice() {
            // Visual Studio 2019 and later accept a plain `10.0`. Each supported
            // generator is Visual Studio 2022 or later.
            b"10.0" => {
                set_windows_sdk(cx, b"10.0", &system_version);
                return Ok(());
            }
            value if value.starts_with(b"10.0.") => {
                return select_windows10_sdk(cx, name, Some(&requested), &system, &system_version);
            }
            b"8.1" if win81_sdk_installed(cx.host()) => {
                set_windows_sdk(cx, b"8.1", &system_version);
                return Ok(());
            }
            b"8.1" => format!(
                "Generator\n  {name}\ngiven platform specification containing a\n  \
                 version=8.1\nfield, but the Windows 8.1 SDK is not installed.\n"
            ),
            b"" => format!(
                "Generator\n  {name}\ngiven platform specification with empty\n  \
                 version=\nfield.\n"
            ),
            value => format!(
                "Generator\n  {name}\ngiven platform specification containing a\n  \
                 version={}\nfield with unsupported value.\n",
                String::from_utf8_lossy(value)
            ),
        };
        return Err(crate::command_error(cx, message));
    }
    // A Windows 10 or later target selects a Windows 10 SDK. Without a Windows
    // 8.1 SDK, an older target also selects a Windows 10 SDK.
    if system_version.starts_with(b"10.0") || !win81_sdk_installed(cx.host()) {
        return select_windows10_sdk(cx, name, None, &system, &system_version);
    }
    // `CMP0149` NEW searches for a Windows 10 SDK also for an older target.
    if cx.policy(CMP0149) == wefti_diag::PolicyStatus::New {
        let sdk = windows10_sdk_version(cx, None, &system_version);
        if !sdk.is_empty() {
            set_windows_sdk(cx, &sdk, &system_version);
            return Ok(());
        }
    }
    // Visual Studio 2019 and later name the Windows 8.1 SDK explicitly.
    if version_compare(&system_version, b"8.1") != std::cmp::Ordering::Greater {
        set_windows_sdk(cx, b"8.1", &system_version);
    }
    Ok(())
}

/// `cmGlobalVisualStudio14Generator::SelectWindows10SDK`: select the Windows 10
/// SDK that matches `requested`, or the default Windows 10 SDK.
fn select_windows10_sdk(
    cx: &mut Cx<'_>,
    name: &str,
    requested: Option<&BString>,
    system: &[u8],
    system_version: &[u8],
) -> Result<(), CmdError> {
    let sdk = windows10_sdk_version(cx, requested.map(|value| value.as_slice()), system_version);
    if sdk.is_empty() {
        if let Some(requested) = requested {
            let message = format!(
                "Generator\n  {name}\ngiven platform specification with\n  version={}\n\
                 field, but no Windows SDK with that version was found.",
                String::from_utf8_lossy(requested)
            );
            return Err(crate::command_error(cx, message));
        }
        if system == b"WindowsStore" {
            return Err(crate::command_error(
                cx,
                "Could not find an appropriate version of the Windows 10 SDK installed on \
                 this machine",
            ));
        }
    }
    set_windows_sdk(cx, &sdk, system_version);
    Ok(())
}

/// `cmGlobalVisualStudio14Generator::SetWindowsTargetPlatformVersion`.
///
/// The variable is always set, also to an empty value when no SDK was found.
/// The project files then name no SDK, and MSBuild uses its default.
fn set_windows_sdk(cx: &mut Cx<'_>, sdk: &[u8], system_version: &[u8]) {
    if !sdk.is_empty() && version_compare(sdk, system_version) != std::cmp::Ordering::Equal {
        let line = format!(
            "-- Selecting Windows SDK version {} to target Windows {}.\n",
            String::from_utf8_lossy(sdk),
            String::from_utf8_lossy(system_version)
        );
        cx.host()
            .write_out(wefti_host::Stream::Stdout, line.as_bytes());
    }
    cx.set_var(SDK_VERSION, sdk.into());
}

/// `cmGlobalVisualStudio14Generator::GetWindows10SDKVersion`. An empty result
/// means that no SDK matches.
fn windows10_sdk_version(
    cx: &mut Cx<'_>,
    requested: Option<&[u8]>,
    system_version: &[u8],
) -> BString {
    let host = cx.host();
    let mut roots = Vec::new();
    if let Some(root) = host
        .env_get(b"CMAKE_WINDOWS_KITS_10_DIR")
        .filter(|root| !root.is_empty())
    {
        roots.push(unix_slashes(&root));
    }
    if let Some(root) = kits_root(host, b"KitsRoot10") {
        roots.push(root);
    }
    let mut sdks: Vec<BString> = Vec::new();
    for root in &roots {
        let include = path::to_native(root).join("Include");
        let Ok(entries) = host.read_dir(&include) else {
            continue;
        };
        for entry in entries {
            let dir = include.join(path::to_native(&entry.name));
            let is_dir = host
                .metadata(&dir, Follow::Yes)
                .is_ok_and(|meta| meta.kind == FileKind::Dir);
            // Only the UCRT of an SDK without `um/windows.h` is installed.
            let has_windows_h = host
                .metadata(&dir.join("um/windows.h"), Follow::Yes)
                .is_ok_and(|meta| meta.kind == FileKind::File);
            if is_dir && has_windows_h && !sdks.contains(&entry.name) {
                sdks.push(entry.name);
            }
        }
    }
    let maximum = cx.var(SDK_MAXIMUM);
    // Visual Studio 2017 and later have no default maximum. An off value
    // also means no maximum.
    if let Some(maximum) = maximum.filter(|value| !wefti_base::truth::is_off(value)) {
        sdks.retain(|sdk| version_compare(sdk, &maximum) != std::cmp::Ordering::Greater);
    }
    sdks.sort_by(|left, right| version_compare(right, left));
    if let Some(requested) = requested {
        // The caller reports a missing exact version.
        return sdks
            .into_iter()
            .find(|sdk| version_compare(sdk, requested) == std::cmp::Ordering::Equal)
            .unwrap_or_default();
    }
    let preferred = if cx.policy(CMP0149) == wefti_diag::PolicyStatus::New {
        cx.host().env_get(b"WindowsSDKVersion")
    } else {
        Some(system_version.into())
    };
    if let Some(preferred) = preferred
        && let Some(sdk) = sdks
            .iter()
            .find(|sdk| version_compare(sdk, &preferred) == std::cmp::Ordering::Equal)
    {
        return sdk.clone();
    }
    sdks.into_iter().next().unwrap_or_default()
}

/// `cmGlobalVisualStudioVersionedGenerator::IsWin81SDKInstalled`, by the registry.
fn win81_sdk_installed(host: &dyn wefti_host::Host) -> bool {
    kits_root(host, b"KitsRoot81").is_some_and(|root| {
        host.metadata(
            &path::to_native(&root).join("include/um/windows.h"),
            Follow::Yes,
        )
        .is_ok_and(|meta| meta.kind == FileKind::File)
    })
}

/// Read an installed Windows Kits root from `HKLM`, then from `HKCU` (32-bit view).
fn kits_root(host: &dyn wefti_host::Host, name: &[u8]) -> Option<BString> {
    [
        wefti_host::RegistryRoot::LocalMachine,
        wefti_host::RegistryRoot::CurrentUser,
    ]
    .into_iter()
    .find_map(|root| {
        host.registry_value(
            root,
            KITS_ROOTS,
            Some(name),
            wefti_host::RegistryView::Bits32,
        )
        .ok()
        .flatten()
        .filter(|value| !value.is_empty())
    })
    .map(|root| unix_slashes(&root))
}

/// `cmSystemTools::ConvertToUnixSlashes`: forward slashes and no trailing slash.
fn unix_slashes(value: &[u8]) -> BString {
    let mut out: Vec<u8> = value
        .iter()
        .map(|&byte| if byte == b'\\' { b'/' } else { byte })
        .collect();
    while out.len() > 1 && out.last() == Some(&b'/') && !out.ends_with(b":/") {
        out.pop();
    }
    out.into()
}

/// `cmSystemTools::VersionCompare`: compare the numeric components in order.
/// Any one character separates components, and a missing component is zero.
fn version_compare(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    fn component(text: &[u8], at: &mut usize) -> u64 {
        let mut value = 0u64;
        while let Some(digit) = text.get(*at).filter(|byte| byte.is_ascii_digit()) {
            value = value
                .saturating_mul(10)
                .saturating_add(u64::from(digit - b'0'));
            *at += 1;
        }
        value
    }
    let digit_at = |text: &[u8], at: usize| text.get(at).is_some_and(u8::is_ascii_digit);
    let (mut left_at, mut right_at) = (0, 0);
    while digit_at(left, left_at) || digit_at(right, right_at) {
        let order = component(left, &mut left_at).cmp(&component(right, &mut right_at));
        if order != std::cmp::Ordering::Equal {
            return order;
        }
        if left.get(left_at) == Some(&b'.') {
            left_at += 1;
        }
        if right.get(right_at) == Some(&b'.') {
            right_at += 1;
        }
    }
    std::cmp::Ordering::Equal
}
