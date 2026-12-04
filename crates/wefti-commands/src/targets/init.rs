//! Target property defaults captured at creation.

use wefti_base::{BString, ByteSlice, list};
use wefti_eval::Cx;
use wefti_model::{BT, GeneratorKind, LinkItem, Target, TargetKind, UsageField};

#[path = "generated_init.rs"]
mod generated_init;

use generated_init::TARGET_PROP_INITS;

const EXTRA_TARGET_PROP_INITS: &[(&str, &str)] = &[
    (
        "OSX_ARCHITECTURES_<CONFIG>",
        "CMAKE_OSX_ARCHITECTURES_<CONFIG>",
    ),
    ("LINKER_TYPE", "CMAKE_LINKER_TYPE"),
    ("OSX_DEPLOYMENT_TARGET", "CMAKE_OSX_DEPLOYMENT_TARGET"),
    ("OSX_SYSROOT", "CMAKE_OSX_SYSROOT"),
    ("UNITY_BUILD_UNIQUE_ID", "CMAKE_UNITY_BUILD_UNIQUE_ID"),
];

const BUILD_DEFAULTS: &[(&str, &str)] = &[
    ("SKIP_BUILD_RPATH", "OFF"),
    ("BUILD_WITH_INSTALL_RPATH", "OFF"),
    ("INSTALL_RPATH", ""),
    ("INSTALL_RPATH_USE_LINK_PATH", "OFF"),
    ("EXPORT_COMPILE_COMMANDS", ""),
    ("OSX_ARCHITECTURES", ""),
];

/// Apply the target property defaults in effect when the target is created.
pub(crate) fn initialize(cx: &mut Cx<'_>, target: &mut Target) {
    super::properties::initialize_file_set_properties(target);
    let builds = !target.is_imported()
        && !matches!(
            target.kind,
            TargetKind::InterfaceLibrary | TargetKind::Utility
        );
    if builds {
        for &(property, value) in BUILD_DEFAULTS {
            target.props.set(property.into(), value.into());
        }
        if matches!(
            target.kind,
            TargetKind::SharedLibrary | TargetKind::ModuleLibrary
        ) {
            target
                .props
                .set("POSITION_INDEPENDENT_CODE".into(), "True".into());
        }
        inherit_directory_usage(cx, target);
    }
    initialize_from_variables(cx, target, builds);
    if target.is_imported()
        || cx
            .project()
            .dir(target.dir)
            .props
            .get(b"SYSTEM")
            .is_some_and(|value| wefti_base::truth::is_on(value))
    {
        target.props.set("SYSTEM".into(), "ON".into());
    }
    let definitions: Vec<_> = cx
        .global()
        .defined_props
        .iter()
        .filter(|entry| entry.scope == b"TARGET")
        .filter_map(|entry| Some((entry.name.clone(), entry.initialize_from_variable.clone()?)))
        .collect();
    for (property, variable) in definitions {
        if let Some(value) = cx.var(&variable) {
            target.props.set(property, value);
        }
    }
}

fn initialize_from_variables(cx: &mut Cx<'_>, target: &mut Target, builds: bool) {
    let generator = cx
        .project()
        .generator
        .or_else(|| GeneratorKind::from_name(&cx.var_or_empty(b"CMAKE_GENERATOR")));
    if builds && matches!(generator, Some(GeneratorKind::VisualStudio(_))) {
        for entry in list::split(&cx.var_or_empty(b"CMAKE_VS_GLOBALS"), list::Empty::Drop) {
            if let Some((name, value)) = entry.split_once_str(b"=")
                && !name.is_empty()
            {
                let key = [b"VS_GLOBAL_", name].concat();
                target.props.set(key.into(), value.into());
            }
        }
    }
    let xcode = generator == Some(GeneratorKind::Xcode);
    let multi_config = generator.is_some_and(GeneratorKind::multi_config);
    let mut configs = active_configurations(cx, multi_config);
    for config in &mut configs {
        config.make_ascii_uppercase();
    }
    for &(property, variable) in TARGET_PROP_INITS.iter().chain(EXTRA_TARGET_PROP_INITS) {
        // The compiler flag resolver uses these defaults when the property is unset.
        if variable.ends_with("_EXTENSIONS_DEFAULT") {
            continue;
        }
        if !applies_to_target(target, property, variable, builds, xcode) {
            continue;
        }
        if property.contains("<CONFIG>") {
            for config in &configs {
                let variable = substitute_config(variable, config);
                if let Some(value) = cx.var(&variable) {
                    target.props.set(substitute_config(property, config), value);
                }
            }
        } else if let Some(value) = cx.var(variable.as_bytes()) {
            target.props.set(property.into(), value);
        }
    }
}

fn applies_to_target(
    target: &Target,
    property: &str,
    variable: &str,
    builds: bool,
    xcode: bool,
) -> bool {
    use TargetKind::{Executable, InterfaceLibrary, SharedLibrary, StaticLibrary};

    let kind = target.kind;
    if kind == TargetKind::Utility {
        return matches!(
            property,
            "FOLDER"
                | "VERIFY_INTERFACE_HEADER_SETS"
                | "VERIFY_PRIVATE_HEADER_SETS"
                | "DOTNET_SDK"
                | "DOTNET_TARGET_FRAMEWORK"
                | "DOTNET_TARGET_FRAMEWORK_VERSION"
                | "VS_USE_DEBUG_LIBRARIES"
        ) || (property == "XCODE_GENERATE_SCHEME" && xcode);
    }
    match property {
        "FOLDER"
        | "VERIFY_INTERFACE_HEADER_SETS"
        | "VERIFY_PRIVATE_HEADER_SETS"
        | "EXPORT_FIND_PACKAGE_NAME"
        | "MAP_IMPORTED_CONFIG_<CONFIG>" => true,
        "ANDROID_GUI"
        | "CROSSCOMPILING_EMULATOR"
        | "DEBUGGER_WORKING_DIRECTORY"
        | "TEST_LAUNCHER"
        | "VS_DEBUGGER_COMMAND"
        | "VS_DEBUGGER_COMMAND_ARGUMENTS"
        | "VS_DEBUGGER_ENVIRONMENT"
        | "VS_DEBUGGER_WORKING_DIRECTORY" => kind == Executable,
        "MACOSX_BUNDLE" | "WIN32_EXECUTABLE" => builds && kind == Executable,
        "AIX_EXPORT_ALL_SYMBOLS" | "WINDOWS_EXPORT_ALL_SYMBOLS" => {
            matches!(kind, Executable | SharedLibrary)
        }
        "AIX_SHARED_LIBRARY_ARCHIVE" => builds && kind == SharedLibrary,
        "ENABLE_EXPORTS" if variable == "CMAKE_SHARED_LIBRARY_ENABLE_EXPORTS" => {
            kind == SharedLibrary
        }
        "ENABLE_EXPORTS" => kind == Executable,
        "DOTNET_SDK"
        | "LINK_LIBRARIES_ONLY_TARGETS"
        | "LINK_LIBRARIES_STRATEGY"
        | "VS_USE_DEBUG_LIBRARIES" => !target.is_imported(),
        "DOTNET_TARGET_FRAMEWORK" | "DOTNET_TARGET_FRAMEWORK_VERSION" => kind != InterfaceLibrary,
        "<CONFIG>_POSTFIX" => !matches!(kind, Executable | InterfaceLibrary),
        "FRAMEWORK_MULTI_CONFIG_POSTFIX_<CONFIG>" => matches!(kind, SharedLibrary | StaticLibrary),
        "XCODE_GENERATE_SCHEME" => xcode,
        _ if property.starts_with("XCODE_") => xcode && builds,
        _ if property.ends_with("_<CONFIG>") => kind != InterfaceLibrary,
        _ => builds,
    }
}

fn active_configurations(cx: &mut Cx<'_>, multi_config: bool) -> Vec<BString> {
    if multi_config {
        list::split(
            &cx.var_or_empty(b"CMAKE_CONFIGURATION_TYPES"),
            list::Empty::Drop,
        )
    } else {
        let config = cx.var_or_empty(b"CMAKE_BUILD_TYPE");
        if config.is_empty() {
            Vec::new()
        } else {
            vec![config]
        }
    }
}

fn substitute_config(template: &str, config: &[u8]) -> BString {
    match template.split_once("<CONFIG>") {
        Some((prefix, suffix)) => [prefix.as_bytes(), config, suffix.as_bytes()]
            .concat()
            .into(),
        None => template.into(),
    }
}

fn inherit_directory_usage(cx: &mut Cx<'_>, target: &mut Target) {
    let model = cx.project();
    let dir = model.dir(target.dir);
    for field in UsageField::ALL {
        // Generation adds the directory's compile definitions to the target's own definitions.
        if field.on_directory()
            && field != UsageField::CompileDefinitions
            && let Some(entries) = dir.usage.fields.get(&field)
        {
            target.usage.fields.insert(field, entries.clone());
        }
    }
    if let Some(libraries) = dir.props.get(b"LINK_LIBRARIES") {
        let mut libraries = list::split(libraries, list::Empty::Drop).into_iter();
        let mut debug = None;
        while let Some(mut library) = libraries.next() {
            let qualifier = match library.as_slice() {
                b"debug" => Some(true),
                b"optimized" => Some(false),
                _ => None,
            };
            let item = |value| LinkItem {
                opens_lookup_scope: false,
                closes_lookup_scope: false,
                scope: None,
                text: BT::new(value, target.backtrace.clone()),
                lookup_dir: target.dir,
            };
            let (implementation, interface) = if let Some(debug_only) = qualifier {
                let Some(next) = libraries.next() else {
                    break;
                };
                library = next;
                let debug = debug.get_or_insert_with(|| {
                    directory_debug_condition(model.global.props.get(b"DEBUG_CONFIGURATIONS"))
                });
                let condition = if debug_only {
                    debug.clone()
                } else {
                    [b"$<NOT:", debug.as_slice(), b">"].concat().into()
                };
                let conditioned = |name: &[u8]| -> BString {
                    [b"$<", condition.as_slice(), b":", name, b">"]
                        .concat()
                        .into()
                };
                let interface = conditioned(&library);
                let implementation = if model
                    .find_target(target.dir, &library)
                    .and_then(|id| model.target(id))
                    .is_some_and(|linked| !linked.is_imported())
                {
                    conditioned(&[b"$<TARGET_NAME:", library.as_slice(), b">"].concat())
                } else {
                    interface.clone()
                };
                (implementation, interface)
            } else {
                (library.clone(), library)
            };
            let implementation = item(implementation);
            let interface = item(interface);
            target
                .usage
                .link_libraries
                .get_or_insert_default()
                .push(implementation);
            target
                .usage
                .interface_link_libraries
                .get_or_insert_default()
                .push(interface);
        }
    }
}

/// Form the configuration condition for inherited debug link items.
fn directory_debug_condition(configs: Option<&BString>) -> BString {
    let expressions: Vec<_> = configs
        .into_iter()
        .flat_map(|value| list::iter(value, list::Empty::Drop))
        .map(|config| [b"$<CONFIG:".as_slice(), &config.to_ascii_uppercase(), b">"].concat())
        .collect();
    match expressions.as_slice() {
        [] => "$<CONFIG:DEBUG>".into(),
        [expression] => expression.as_slice().into(),
        _ => [b"$<OR:", expressions.join(&b',').as_slice(), b">"]
            .concat()
            .into(),
    }
}

#[cfg(test)]
#[test]
fn inherited_link_items_keep_creation_order_and_configuration_pairs()
-> crate::test_support::TestResult {
    use std::path::Path;
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream};
    use wefti_model::DirId;

    let work = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
    let source = work.join("src");
    let host = Arc::new(PureHost::new(work.into(), work.join("cmake")));
    host.seed_file(
        &source.join("CMakeLists.txt"),
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(p NONE)
        set_property(GLOBAL PROPERTY DEBUG_CONFIGURATIONS "Debug;ASan")
        add_library(dep STATIC dep.c)
        add_library(early STATIC early.c)
        link_libraries(debug dep optimized opt always)
        add_library(lib STATIC lib.c)
        add_executable(exe exe.c)
        add_executable(imported IMPORTED)
        add_library(iface INTERFACE)
        add_custom_target(util)
        link_libraries(later)
        add_subdirectory(child)
        target_link_libraries(lib PRIVATE explicit)
    "#,
    )?;
    host.seed_file(
        &source.join("child/CMakeLists.txt"),
        b"add_library(child STATIC child.c)",
    )?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            work,
            work.join("cmake"),
            work,
        ),
        crate::register_all,
    );
    assert_eq!(
        interp
            .run_configure(&source, &work.join("build"), &[])
            .exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let mut cx = interp.cx();
    let model = cx.project();
    let debug = "$<OR:$<CONFIG:DEBUG>,$<CONFIG:ASAN>>";
    for (name, tail) in [
        (b"lib".as_slice(), Some("$<LINK_ONLY:explicit>")),
        (b"exe", None),
        (b"child", Some("later")),
    ] {
        let id = model
            .find_target(DirId::ROOT, name)
            .ok_or("Missing eligible target.")?;
        let target = model.target(id).ok_or("Missing eligible target data.")?;
        let interface = target
            .usage
            .interface_link_libraries
            .as_deref()
            .ok_or("Missing link interface.")?;
        let expected = [
            format!("$<{debug}:dep>"),
            format!("$<$<NOT:{debug}>:opt>"),
            "always".into(),
        ];
        assert_eq!(
            interface
                .iter()
                .map(|item| item.text.value.to_string())
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .chain(tail.map(String::from))
                .collect::<Vec<_>>()
        );
        let own = target
            .usage
            .link_libraries
            .as_deref()
            .ok_or("Missing link implementation.")?;
        let first = own.first().ok_or("Missing debug link item.")?;
        assert_eq!(first.text.value, format!("$<{debug}:$<TARGET_NAME:dep>>"));
        assert_eq!(first.lookup_dir, target.dir);
        assert!(first.text.backtrace.same_call(&target.backtrace));
        assert!(
            interface
                .first()
                .ok_or("Missing interface link item.")?
                .text
                .backtrace
                .same_call(&target.backtrace)
        );
    }
    for name in [b"early".as_slice(), b"imported", b"iface", b"util"] {
        let id = model
            .find_target(DirId::ROOT, name)
            .ok_or("Missing excluded target.")?;
        let target = model.target(id).ok_or("Missing excluded target data.")?;
        assert!(target.usage.link_libraries.is_none());
        assert!(target.usage.interface_link_libraries.is_none());
    }
    Ok(())
}
