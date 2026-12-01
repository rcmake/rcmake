use std::path::Path;

use wefti_base::BString;
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_host::{Host, PureHost, ReadRange};
use wefti_model::{
    BT, DirId, GeneratorKind, LinkItem, ProjectModel, Target, TargetKind, TargetOrigin, UsageField,
};

use crate::{BuildStep, Invocation, resolve};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn model(system: &str, values: &[(&str, &str)]) -> ProjectModel {
    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    model.set_root_dirs("/project".into(), "/build".into());
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), system.into());
    for &(name, value) in values {
        model.global.props.set(name.into(), value.into());
    }
    model
}

fn target(name: &str, kind: TargetKind, source: &str) -> Target {
    let mut target = Target::new(
        name.into(),
        kind,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target
        .sources
        .push(BT::new(source.into(), Default::default()));
    target
}

fn has(invocation: &Invocation, word: &str) -> bool {
    invocation.argv().iter().any(|arg| arg == word)
}

#[test]
fn link_depends_follows_private_static_dependencies_only_with_cmp0099_new() -> TestResult {
    let host = PureHost::default();
    host.seed_file(Path::new("/project/main.c"), b"")?;
    for policy in [None, Some(PolicyStatus::Old), Some(PolicyStatus::New)] {
        let mut model = model("Linux", &[("CMAKE_C_COMPILER", "cc")]);
        let mut app = target("app", TargetKind::Executable, "main.c");
        if let Some(policy) = policy {
            app.policies.policies.set(PolicyId::new(99), policy)?;
        }
        app.props.set("LINK_DEPENDS".into(), "own.ld".into());
        let link = |name: &str| LinkItem {
            text: BT::new(name.into(), Default::default()),
            lookup_dir: DirId::ROOT,
            scope: None,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
        };
        app.usage.link_libraries = Some(vec![link("wrapper")]);
        model.add_target(app)?;
        let mut wrapper = target("wrapper", TargetKind::StaticLibrary, "main.c");
        wrapper.usage.link_libraries = Some(vec![link("private")]);
        wrapper.usage.interface_link_libraries = Some(vec![link("$<LINK_ONLY:private>")]);
        model.add_target(wrapper)?;
        let mut private = target("private", TargetKind::StaticLibrary, "main.c");
        private.usage.push(
            UsageField::InterfaceLinkDepends,
            BT::new("private.ld".into(), Default::default()),
        );
        model.add_target(private)?;
        let result = resolve(&model, &host, &[])?;
        let inputs = result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Link {
                    step,
                    implicit_inputs,
                    ..
                } if step.output == "app" => Some(implicit_inputs),
                _ => None,
            })
            .ok_or("Missing app link step")?;
        assert!(inputs.iter().any(|input| input == "/project/own.ld"));
        assert_eq!(
            inputs.iter().any(|input| input == "/project/private.ld"),
            policy == Some(PolicyStatus::New),
        );
    }
    Ok(())
}

#[test]
fn lowers_pie_ipo_warning_as_error_and_launcher_arguments() -> TestResult {
    let mut model = model(
        "Darwin",
        &[
            ("CMAKE_CXX_COMPILER", "c++"),
            ("CMAKE_BUILD_TYPE", "Debug"),
            ("CMAKE_CXX_COMPILE_OPTIONS_PIE", "-fPIE"),
            ("CMAKE_CXX_LINK_OPTIONS_PIE", "-fPIE;-Xlinker;-pie"),
            ("CMAKE_CXX_LINK_PIE_SUPPORTED", "1"),
            ("CMAKE_CXX_COMPILE_OPTIONS_PIC", "-fPIC"),
            ("CMAKE_CXX_COMPILE_OPTIONS_IPO", "-flto=thin"),
            ("CMAKE_CXX_LINK_OPTIONS_IPO", "-fuse-ld=lld"),
            ("CMAKE_CXX_COMPILE_OPTIONS_WARNING_AS_ERROR", "-Werror"),
            (
                "CMAKE_CXX_LINK_FLAGS",
                "-Wl,-search_paths_first -Wl,-headerpad_max_install_names",
            ),
            (
                "CMAKE_EXECUTABLE_CREATE_CXX_FLAGS",
                "-Wl,-search_paths_first -Wl,-headerpad_max_install_names",
            ),
        ],
    );
    let mut app = target("app", TargetKind::Executable, "main.cpp");
    app.policies
        .policies
        .set(PolicyId::new(69), PolicyStatus::New)?;
    app.policies
        .policies
        .set(PolicyId::new(83), PolicyStatus::New)?;
    for (name, value) in [
        ("INTERPROCEDURAL_OPTIMIZATION", "OFF"),
        ("INTERPROCEDURAL_OPTIMIZATION_DEBUG", "ON"),
        ("POSITION_INDEPENDENT_CODE", "ON"),
        ("COMPILE_WARNING_AS_ERROR", "ON"),
        ("OSX_ARCHITECTURES", "arm64"),
        (
            "CXX_COMPILER_LAUNCHER",
            "$<$<CONFIG:Debug>:/tool path/wrap;compile argument>",
        ),
        ("CXX_LINKER_LAUNCHER", "/tool path/wrap;link argument"),
    ] {
        app.props.set(name.into(), value.into());
    }
    model.add_target(app)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/project/main.cpp"), b"int main() {}")?;
    for disabled in [false, true] {
        if disabled {
            model
                .global
                .props
                .set("_WEFTI_NO_WARNING_AS_ERROR".into(), "ON".into());
        }
        let result = resolve(&model, &host, &[])?;
        let [
            BuildStep::Compile {
                invocation: compiler,
                ..
            },
            BuildStep::Link { invocations, .. },
        ] = result.graphs[0].steps.as_slice()
        else {
            panic!("Expected one compile and one link step")
        };
        let [linker] = invocations.as_slice() else {
            panic!("Expected one link invocation")
        };
        assert_eq!(
            compiler.argv().to_vec()[..2],
            ["/tool path/wrap", "compile argument"]
        );
        assert_eq!(
            linker.argv().to_vec()[..2],
            ["/tool path/wrap", "link argument"]
        );
        for invocation in [compiler, linker] {
            for flag in ["-fPIE", "-flto=thin", "-arch", "arm64"] {
                assert!(has(invocation, flag), "Missing {flag} in {invocation:?}");
            }
            assert!(!has(invocation, "-fPIC"));
        }
        assert_eq!(has(compiler, "-Werror"), !disabled);
        assert!(has(linker, "-pie") && has(linker, "-fuse-ld=lld"));
        for flag in [
            "-Wl,-search_paths_first",
            "-Wl,-headerpad_max_install_names",
        ] {
            assert_eq!(linker.argv().iter().filter(|arg| *arg == flag).count(), 1);
        }
    }
    Ok(())
}

#[test]
fn creates_and_reuses_a_language_specific_pch() -> TestResult {
    let mut model = model(
        "Linux",
        &[
            ("CMAKE_CXX_COMPILER", "c++"),
            ("CMAKE_PCH_EXTENSION", ".gch"),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH",
                "-x;c++-header;-include;<PCH_HEADER>",
            ),
            ("CMAKE_CXX_COMPILE_OPTIONS_USE_PCH", "-include;<PCH_HEADER>"),
        ],
    );
    let precompiled = if cfg!(windows) {
        "C:/headers/local.hxx"
    } else {
        "/headers/local.hxx"
    };
    let mut provider = target("provider", TargetKind::StaticLibrary, "provider.cpp");
    provider.usage.push(
        UsageField::PrecompileHeaders,
        BT::new(
            "$<$<COMPILE_LANGUAGE:CXX>:<vector$<ANGLE-R>>>".into(),
            Default::default(),
        ),
    );
    provider.usage.push(
        UsageField::PrecompileHeaders,
        BT::new(precompiled.into(), Default::default()),
    );
    let provider = model.add_target(provider)?;
    let mut consumer = target("consumer", TargetKind::Executable, "consumer.cpp");
    consumer
        .props
        .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), "provider".into());
    model.add_target(consumer)?;
    let host = PureHost::default();
    for file in ["provider.cpp", "consumer.cpp"] {
        host.seed_file(&Path::new("/project").join(file), b"int main() {}")?;
    }
    let result = resolve(&model, &host, &[])?;
    let header = "/build/CMakeFiles/provider.dir/cmake_pch.hxx";
    let artifact = "CMakeFiles/provider.dir/cmake_pch.hxx.gch";
    let contents = host.read(Path::new(header), ReadRange::All { limit: 4096 })?;
    assert!(
        contents
            .windows(b"#include <vector>".len())
            .any(|word| word == b"#include <vector>")
    );
    assert!(String::from_utf8(contents)?.contains(&format!("#include \"{precompiled}\"")));
    let graph = &result.graphs[0];
    assert_eq!(graph.targets[1].depends, vec![provider.index()]);
    assert_eq!(
        result.compile_inputs.get(artifact.as_bytes()),
        Some(&vec![BString::from(header)])
    );
    for step in &graph.steps {
        if let BuildStep::Compile {
            object, invocation, ..
        } = step
        {
            assert!(has(invocation, "-include") && has(invocation, header));
            if object == artifact {
                assert!(has(invocation, "c++-header"));
            } else {
                assert_eq!(
                    result.compile_inputs.get(object),
                    Some(&vec![header.into(), artifact.into()])
                );
            }
        } else if let BuildStep::Link { inputs, .. } = step {
            assert!(!inputs.iter().any(|input| input == artifact));
        }
    }
    Ok(())
}

#[test]
fn pch_creation_uses_the_flags_of_its_own_language() -> TestResult {
    let mut model = model(
        "Linux",
        &[
            ("CMAKE_C_COMPILER", "cc"),
            ("CMAKE_CXX_COMPILER", "c++"),
            ("CMAKE_C_FLAGS", "-DONLY_C"),
            ("CMAKE_CXX_FLAGS", "-DONLY_CXX"),
            ("CMAKE_PCH_EXTENSION", ".gch"),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH",
                "-x;c++-header;-include;<PCH_HEADER>",
            ),
            ("CMAKE_CXX_COMPILE_OPTIONS_USE_PCH", "-include;<PCH_HEADER>"),
        ],
    );
    // The C source comes first, so the C compile group has index 0.
    let mut app = target("app", TargetKind::Executable, "main.c");
    app.sources
        .push(BT::new("extra.cpp".into(), Default::default()));
    app.usage.push(
        UsageField::PrecompileHeaders,
        BT::new(
            "$<$<COMPILE_LANGUAGE:CXX>:<vector$<ANGLE-R>>>".into(),
            Default::default(),
        ),
    );
    let app = model.add_target(app)?;
    let host = PureHost::default();
    for file in ["main.c", "extra.cpp"] {
        host.seed_file(&Path::new("/project").join(file), b"int main() {}")?;
    }
    let result = resolve(&model, &host, &[])?;
    let resolved = result
        .targets
        .iter()
        .find(|resolved| resolved.id == app)
        .ok_or("Missing resolved app")?;
    assert_eq!(resolved.compile_groups[0].language, "C");
    let mut create = None;
    let mut c_compile = None;
    for step in &result.graphs[0].steps {
        if let BuildStep::Compile {
            source, invocation, ..
        } = step
        {
            if has(invocation, "c++-header") {
                create = Some(invocation);
            } else if source.ends_with(b"main.c") {
                c_compile = Some(invocation);
            }
        }
    }
    // The C++ precompiled header compiles with the C++ flags, not with the
    // flags of compile group 0.
    let create = create.ok_or("Missing precompiled header creation")?;
    assert!(has(create, "-DONLY_CXX"));
    assert!(!has(create, "-DONLY_C"));
    let c_compile = c_compile.ok_or("Missing C compile")?;
    assert!(has(c_compile, "-DONLY_C"));
    assert!(!has(c_compile, "-DONLY_CXX"));
    Ok(())
}

#[test]
fn windows_shared_library_does_not_pass_pic_flags_to_resource_compiler() -> TestResult {
    let mut model = model(
        "Windows",
        &[
            ("CMAKE_C_COMPILER", "cl.exe"),
            ("CMAKE_C_COMPILER_ID", "MSVC"),
            ("CMAKE_RC_COMPILER", "rc.exe"),
            (
                "CMAKE_RC_COMPILE_OBJECT",
                "<CMAKE_RC_COMPILER> <DEFINES> <FLAGS> /fo <OBJECT> <SOURCE>",
            ),
        ],
    );
    let mut library = target("zlib", TargetKind::SharedLibrary, "zlib.c");
    library
        .sources
        .push(BT::new("win32/zlib1.rc".into(), Default::default()));
    model.add_target(library)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/project/zlib.c"), b"void version(void) {}")?;
    host.seed_file(Path::new("/project/win32/zlib1.rc"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let invocation = result.graphs[0]
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Compile {
                source, invocation, ..
            } if source.ends_with(b"/win32/zlib1.rc") => Some(invocation),
            _ => None,
        })
        .ok_or("Missing resource compile step")?;
    assert_eq!(
        invocation.argv().first().map(|word| word.as_slice()),
        Some(b"rc.exe".as_slice())
    );
    assert!(!has(invocation, "-fPIC"));
    assert!(!has(invocation, "-fPIE"));
    Ok(())
}

#[test]
fn apple_universal_pch_uses_one_create_per_architecture() -> TestResult {
    let mut model = model(
        "Darwin",
        &[
            ("CMAKE_CXX_COMPILER", "clang++"),
            ("CMAKE_PCH_EXTENSION", ".pch"),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH",
                "-x;c++-header;-include;<PCH_HEADER>",
            ),
            ("CMAKE_CXX_COMPILE_OPTIONS_USE_PCH", "-include;<PCH_HEADER>"),
            ("CMAKE_OSX_ARCHITECTURES", "arm64;x86_64"),
            ("CMAKE_APPLE_ARCH_SYSROOTS", "/arm SDK;/intel SDK"),
        ],
    );
    let mut library = target("lib", TargetKind::StaticLibrary, "lib.cpp");
    library
        .props
        .set("OSX_ARCHITECTURES".into(), "x86_64;arm64".into());
    library.usage.push(
        UsageField::PrecompileHeaders,
        BT::new("<vector>".into(), Default::default()),
    );
    model.add_target(library)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/project/lib.cpp"), b"int one() { return 1; }")?;
    let result = resolve(&model, &host, &[])?;
    let compiles = result.graphs[0]
        .steps
        .iter()
        .filter_map(|step| match step {
            BuildStep::Compile {
                object, invocation, ..
            } => Some((object, invocation)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let plain = host.read(
        Path::new("/build/CMakeFiles/lib.dir/cmake_pch.hxx"),
        wefti_host::ReadRange::All { limit: 4096 },
    )?;
    assert_eq!(plain, b"/* generated by CMake */\n\n#ifdef __cplusplus\n#include <vector>\n#endif // __cplusplus\n");
    assert_eq!(compiles.len(), 3);
    for ((object, invocation), (arch, sdk)) in compiles.iter().zip([
        ("x86_64", "-isysroot/intel SDK"),
        ("arm64", "-isysroot/arm SDK"),
    ]) {
        assert!(object.to_string().contains(arch));
        let args = &invocation.argv();
        assert_eq!(args.iter().filter(|arg| *arg == b"-arch").count(), 1);
        assert!(has(invocation, arch));
        assert!(has(invocation, &format!("-Xarch_{arch}")));
        assert!(has(invocation, sdk));
    }
    let (object, consumer) = compiles[2];
    assert!(has(
        consumer,
        "-include/build/CMakeFiles/lib.dir/cmake_pch_x86_64.hxx"
    ));
    assert!(has(
        consumer,
        "-include/build/CMakeFiles/lib.dir/cmake_pch_arm64.hxx"
    ));
    assert_eq!(result.compile_inputs[object].len(), 4);
    Ok(())
}

fn linked_pch_model() -> ProjectModel {
    model(
        "Windows",
        &[
            ("CMAKE_CXX_COMPILER", "cl.exe"),
            ("CMAKE_CXX_COMPILER_ID", "MSVC"),
            ("CMAKE_LINK_PCH", "ON"),
            ("CMAKE_PCH_COPY_COMPILE_PDB", "ON"),
            ("CMAKE_BUILD_TYPE", "Debug"),
            (
                "CMAKE_MSVC_DEBUG_INFORMATION_FORMAT_DEFAULT",
                "$<$<CONFIG:Debug>:ProgramDatabase>",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_MSVC_DEBUG_INFORMATION_FORMAT_ProgramDatabase",
                "-Zi",
            ),
            ("CMAKE_PCH_EXTENSION", ".pch"),
            ("CMAKE_CXX_OUTPUT_EXTENSION", ".obj"),
            (
                "CMAKE_CXX_COMPILE_OBJECT",
                "<CMAKE_CXX_COMPILER> <FLAGS> /Fo<OBJECT> -c <SOURCE>",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH",
                "/Yc<PCH_HEADER>;/FI<PCH_HEADER>;/Fp<PCH_FILE>",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_USE_PCH",
                "/Yu<PCH_HEADER>;/FI<PCH_HEADER>;/Fp<PCH_FILE>",
            ),
        ],
    )
}

#[test]
fn linked_pch_has_two_outputs_and_reuse_links_the_provider_object_once() -> TestResult {
    let mut model = linked_pch_model();
    let mut provider = target("provider", TargetKind::ObjectLibrary, "provider.cpp");
    provider.usage.push(
        UsageField::PrecompileHeaders,
        BT::new("<vector>".into(), Default::default()),
    );
    model.add_target(provider)?;
    let mut consumer = target("consumer", TargetKind::Executable, "consumer.cpp");
    consumer
        .props
        .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), "provider".into());
    model.add_target(consumer)?;
    let host = PureHost::default();
    for file in ["provider.cpp", "consumer.cpp"] {
        host.seed_file(&Path::new("/project").join(file), b"int main() {}")?;
    }
    let result = resolve(&model, &host, &[])?;
    let graph = &result.graphs[0];
    let (object, pch) = graph
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Compile {
                object,
                byproducts,
                invocation,
                ..
            } => {
                let pch = byproducts.first()?;
                assert!(has(invocation, &format!("/Fo{object}")));
                // The `/Fp` option names the absolute file; the byproduct is
                // relative to the build root.
                assert!(has(invocation, &format!("/Fp/build/{pch}")));
                assert!(has(invocation, "-Zi"));
                Some((object, pch))
            }
            _ => None,
        })
        .ok_or("Missing precompiled header creation")?;
    assert!(object.ends_with(b".obj") && pch.ends_with(b".pch"));
    assert!(
        graph
            .steps
            .iter()
            .any(|step| matches!(step, BuildStep::Link { inputs, .. }
        if inputs.iter().filter(|path| *path == object).count() == 1 && !inputs.contains(pch)))
    );
    assert!(
        result
            .compile_inputs
            .values()
            .any(|files| files.contains(pch))
    );
    Ok(())
}

#[test]
fn pch_consumers_share_one_compile_pdb_copy_and_merge_edit_and_continue() -> TestResult {
    let host = PureHost::default();
    for file in ["provider.cpp", "other.cpp", "first.cpp", "second.cpp"] {
        host.seed_file(&Path::new("/project").join(file), b"")?;
    }
    for (kind, destination, provider_count) in [
        (TargetKind::ObjectLibrary, "shared", 1),
        (TargetKind::StaticLibrary, "shared", 1),
        (TargetKind::StaticLibrary, "symbols", 1),
        (TargetKind::StaticLibrary, "shared", 2),
    ] {
        let mut model = linked_pch_model();
        for name in ["provider", "other"].into_iter().take(provider_count) {
            let mut provider = target(name, kind, &format!("{name}.cpp"));
            provider.usage.push(
                UsageField::PrecompileHeaders,
                BT::new("<vector>".into(), Default::default()),
            );
            provider
                .props
                .set("COMPILE_PDB_NAME".into(), "shared".into());
            let dir = if name == "provider" {
                "symbols"
            } else {
                "other"
            };
            provider
                .props
                .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), dir.into());
            model.add_target(provider)?;
        }
        for (name, dir, owner, flag) in [
            ("first", destination.to_owned(), "provider", "/Zi"),
            (
                "second",
                format!("sub/../{destination}"),
                if provider_count == 1 {
                    "provider"
                } else {
                    "other"
                },
                "/ZI",
            ),
        ] {
            let mut consumer = target(name, TargetKind::Executable, &format!("{name}.cpp"));
            consumer
                .props
                .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), owner.into());
            consumer
                .props
                .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), dir.into());
            consumer.usage.push(
                UsageField::CompileOptions,
                BT::new(flag.into(), Default::default()),
            );
            model.add_target(consumer)?;
        }

        let result = resolve(&model, &host, &[]);
        if provider_count == 2 {
            let Err(error) = result else {
                return Err("Expected the resolver to reject two PCH providers.".into());
            };
            assert!(
                error.to_string().contains("provider and other use the same compile PDB destination /build/shared/shared.pdb"),
                "{error}",
            );
            continue;
        }
        let result = result?;
        let graph = result.graphs.first().ok_or("Missing build graph.")?;
        if destination == "symbols" {
            assert!(graph.pch_pdb_targets.is_empty());
            continue;
        }
        let indices = graph.pch_pdb_targets.iter().copied().collect::<Vec<_>>();
        let [copy_index] = indices.as_slice() else {
            return Err("Expected one shared PDB copy target.".into());
        };
        let copy = graph
            .targets
            .get(*copy_index)
            .ok_or("Missing copy target.")?;
        let [provider] = copy.depends.as_slice() else {
            return Err("Expected one PCH provider.".into());
        };
        for target in graph
            .targets
            .iter()
            .filter(|target| target.name != "provider" && target.name != copy.name)
        {
            assert!(target.depends.contains(copy_index), "{target:?}");
        }
        let [step] = copy.steps.as_slice() else {
            return Err("Expected one shared PDB copy step.".into());
        };
        let Some(BuildStep::Custom(step)) = graph.steps.get(*step) else {
            return Err("Expected a custom build step.".into());
        };
        assert_eq!(step.byproducts, ["shared/shared.pdb", "shared/shared.idb"]);
        let script = step.depends.last().ok_or("Missing copy script.")?;
        let script = host.read(
            &Path::new("/build").join(wefti_host::path::to_native(script)),
            ReadRange::All { limit: 10_000 },
        )?;
        let lock = std::str::from_utf8(&script)?
            .lines()
            .find_map(|line| line.strip_prefix("file(LOCK \""))
            .ok_or("Missing PDB lock.")?;
        assert!(
            lock.starts_with("/build/CMakeFiles/wefti-pch-pdb/"),
            "{lock}"
        );
        assert!(
            lock.ends_with(".lock\" GUARD PROCESS TIMEOUT 30)"),
            "{lock}"
        );
        let completion: Vec<_> = graph
            .targets
            .get(*provider)
            .ok_or("Missing provider target.")?
            .steps
            .iter()
            .filter_map(|&step| match graph.steps.get(step)? {
                BuildStep::Compile { object, .. } if kind == TargetKind::ObjectLibrary => {
                    Some(object.clone())
                }
                BuildStep::Link { step, .. } => Some(step.output.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            step.depends.split_last().ok_or("Missing copy inputs.")?.1,
            completion
        );
    }
    Ok(())
}

#[test]
fn pch_database_copies_are_specific_to_the_destination_and_configuration() -> TestResult {
    let host = PureHost::default();
    for file in ["provider.cpp", "first.cpp", "second.cpp", "embedded.cpp"] {
        host.seed_file(&Path::new("/project").join(file), b"")?;
    }
    let mut model = linked_pch_model();
    model.generator = Some(GeneratorKind::NinjaMultiConfig);
    model
        .dir_mut(DirId::ROOT)
        .vars
        .insert("CMAKE_CONFIGURATION_TYPES".into(), "Debug;Release".into());
    let mut provider = target("provider", TargetKind::StaticLibrary, "provider.cpp");
    provider.usage.push(
        UsageField::PrecompileHeaders,
        BT::new("<vector>".into(), Default::default()),
    );
    provider
        .props
        .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), "symbols".into());
    model.add_target(provider)?;
    for (name, flag) in [("first", "/Zi"), ("second", "/ZI"), ("embedded", "/Z7")] {
        let mut consumer = target(name, TargetKind::Executable, &format!("{name}.cpp"));
        consumer
            .props
            .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), "provider".into());
        consumer.props.set(
            "COMPILE_PDB_OUTPUT_DIRECTORY_DEBUG".into(),
            format!("{name}-debug").into(),
        );
        consumer.props.set(
            "COMPILE_PDB_OUTPUT_DIRECTORY_RELEASE".into(),
            format!("{name}-release").into(),
        );
        consumer.usage.push(
            UsageField::CompileOptions,
            BT::new(flag.into(), Default::default()),
        );
        model.add_target(consumer)?;
    }
    let configs = ["Debug", "Release"].map(|name| wefti_genex::ConfigId(name.into()));
    let result = resolve(&model, &host, &configs)?;
    assert_eq!(result.graphs.len(), 2);
    for graph in result.graphs {
        let config = graph.config.0.to_ascii_lowercase();
        let config = std::str::from_utf8(&config)?;
        let mut byproducts: Vec<_> = graph
            .pch_pdb_targets
            .iter()
            .filter_map(|&index| graph.targets.get(index))
            .flat_map(|target| &target.steps)
            .filter_map(|&index| match graph.steps.get(index) {
                Some(BuildStep::Custom(step)) => Some(&step.byproducts),
                _ => None,
            })
            .flatten()
            .map(ToString::to_string)
            .collect();
        byproducts.sort();
        assert_eq!(
            byproducts,
            [
                format!("first-{config}/provider.pdb"),
                format!("second-{config}/provider.idb"),
                format!("second-{config}/provider.pdb"),
            ]
        );
    }
    Ok(())
}

#[test]
fn windows_pch_consumers_share_one_copy_and_lock_for_unicode_path_case() -> TestResult {
    for generator in [GeneratorKind::Ninja, GeneratorKind::NinjaMultiConfig] {
        let host = PureHost::default();
        for file in ["provider.cpp", "first.cpp", "second.cpp"] {
            host.seed_file(&Path::new("/project").join(file), b"")?;
        }
        let mut model = linked_pch_model();
        model.generator = Some(generator);
        let mut provider = target("provider", TargetKind::StaticLibrary, "provider.cpp");
        provider.usage.push(
            UsageField::PrecompileHeaders,
            BT::new("<vector>".into(), Default::default()),
        );
        provider
            .props
            .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), "symbols".into());
        model.add_target(provider)?;
        for (name, directory) in [("first", "$<1:ärea>"), ("second", "$<1:ÄREA>")] {
            let mut consumer = target(name, TargetKind::Executable, &format!("{name}.cpp"));
            consumer
                .props
                .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), "provider".into());
            consumer
                .props
                .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), directory.into());
            consumer.usage.push(
                UsageField::CompileOptions,
                BT::new("/Zi".into(), Default::default()),
            );
            model.add_target(consumer)?;
        }
        let configs = ["Debug", "Release"].map(|name| wefti_genex::ConfigId(name.into()));
        let configs = if generator == GeneratorKind::NinjaMultiConfig {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert("CMAKE_CONFIGURATION_TYPES".into(), "Debug;Release".into());
            configs.as_slice()
        } else {
            &configs[..1]
        };
        let result = resolve(&model, &host, configs)?;
        assert_eq!(result.graphs.len(), configs.len());
        let mut locks = std::collections::HashSet::new();
        for graph in &result.graphs {
            let copies = graph.pch_pdb_targets.iter().copied().collect::<Vec<_>>();
            let [copy] = copies.as_slice() else {
                return Err("Expected one compile PDB copy target.".into());
            };
            for name in ["first", "second"] {
                let target = graph
                    .targets
                    .iter()
                    .find(|target| target.name == name)
                    .ok_or("Missing PCH consumer.")?;
                assert!(target.depends.contains(copy), "{target:?}");
            }
            let [index] = graph.targets[*copy].steps.as_slice() else {
                return Err("Expected one compile PDB copy step.".into());
            };
            let Some(BuildStep::Custom(step)) = graph.steps.get(*index) else {
                return Err("Expected a custom build step.".into());
            };
            assert_eq!(step.byproducts, ["ärea/provider.pdb"]);
            let script = step.depends.last().ok_or("Missing copy script.")?;
            let script = host.read(
                &Path::new("/build").join(wefti_host::path::to_native(script)),
                ReadRange::All { limit: 10_000 },
            )?;
            let script = std::str::from_utf8(&script)?;
            let mut lock_lines = script.lines().filter(|line| line.starts_with("file(LOCK "));
            let lock = lock_lines.next().ok_or("Missing PDB lock.")?;
            assert!(lock_lines.next().is_none());
            locks.insert(lock.to_owned());
        }
        assert_eq!(locks.len(), 1, "{generator:?}");
    }
    Ok(())
}
