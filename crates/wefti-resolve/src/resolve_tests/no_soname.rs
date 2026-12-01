//! `CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME`: shared libraries without a SONAME
//! are linked by name (`cmComputeLinkInformation::AddSharedLibNoSOName`).

use super::*;
use crate::resolve_link::no_soname::elf_fixture;
use wefti_model::GeneratorKind;

const MULTIARCH: &str = "/usr/lib/x86_64-linux-gnu";

struct Linked {
    libraries: Vec<(String, bool)>,
    library_paths: Vec<(String, bool)>,
    inputs: Vec<String>,
    command: String,
}

/// Link `app` with `items` on Linux with Ninja, and return its link line.
fn link(
    enabled: bool,
    items: &[&str],
    directories: &[&str],
) -> Result<Linked, Box<dyn std::error::Error>> {
    link_with(enabled, items, directories, |_, _| Ok(()))
}

/// Like [`link`], and let `setup` change the model and the host first.
fn link_with(
    enabled: bool,
    items: &[&str],
    directories: &[&str],
    setup: impl FnOnce(&mut ProjectModel, &PureHost) -> TestResult,
) -> Result<Linked, Box<dyn std::error::Error>> {
    let (mut model, host) = linux(enabled)?;
    setup(&mut model, &host)?;
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(items.iter().map(|item| link_item(item)).collect());
    for directory in directories {
        app.usage
            .push(UsageField::LinkDirectories, entry(directory));
    }
    model.add_target(app)?;
    let result = resolve(&model, &host, &[])?;
    let BuildStep::Link {
        inputs,
        step,
        invocations,
        ..
    } = link_build_step(&result.graphs[0], "app")?
    else {
        return Err("Expected a link step.".into());
    };
    let fragments = |role| {
        step.fragments
            .iter()
            .filter(|fragment| fragment.role == role)
            .map(|fragment| {
                (
                    fragment.text.value.to_string(),
                    fragment.text.backtrace.is_empty(),
                )
            })
            .collect()
    };
    Ok(Linked {
        libraries: fragments(LinkFragmentRole::Libraries),
        library_paths: fragments(LinkFragmentRole::LibraryPath),
        inputs: inputs.iter().map(ToString::to_string).collect(),
        command: invocations
            .first()
            .map(|invocation| invocation.shell_text().to_string())
            .unwrap_or_default(),
    })
}

/// Return a Linux project with Ninja and the library files of the tests.
fn linux(enabled: bool) -> Result<(ProjectModel, PureHost), Box<dyn std::error::Error>> {
    let mut model = project_with_roots("/work/src", "/work/build");
    model.generator = Some(GeneratorKind::Ninja);
    for (name, value) in [
        ("CMAKE_SYSTEM_NAME", "Linux"),
        ("CMAKE_C_COMPILER_ID", "GNU"),
        ("CMAKE_EXECUTABLE_FORMAT", "ELF"),
        ("CMAKE_STATIC_LIBRARY_PREFIX", "lib"),
        ("CMAKE_STATIC_LIBRARY_SUFFIX", ".a"),
        ("CMAKE_SHARED_LIBRARY_PREFIX", "lib"),
        ("CMAKE_SHARED_LIBRARY_SUFFIX", ".so"),
        ("CMAKE_LINK_LIBRARY_FLAG", "-l"),
        ("CMAKE_LIBRARY_PATH_FLAG", "-L"),
        ("CMAKE_SHARED_LIBRARY_RUNTIME_C_FLAG", "-Wl,-rpath,"),
        ("CMAKE_SHARED_LIBRARY_RUNTIME_C_FLAG_SEP", ":"),
        ("CMAKE_PLATFORM_IMPLICIT_LINK_DIRECTORIES", "/lib;/usr/lib"),
        ("CMAKE_LIBRARY_ARCHITECTURE", "x86_64-linux-gnu"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    if enabled {
        model
            .global
            .props
            .set("CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME".into(), "1".into());
    }
    let host = PureHost::new("/work".into(), "/work/cmake".into());
    host.seed_file(Path::new("/work/src/main.c"), b"")?;
    // Ubuntu installs `libm.so` as a GNU ld script.
    let script = b"/* GNU ld script */\nGROUP ( /lib/x86_64-linux-gnu/libm.so.6 )\n";
    host.seed_file(&Path::new(MULTIARCH).join("libm.so"), script)?;
    host.seed_file(&Path::new(MULTIARCH).join("librt.a"), b"!<arch>\n")?;
    host.symlink(
        Path::new("libbaz.so.1"),
        &Path::new(MULTIARCH).join("libbaz.so"),
    )?;
    host.seed_file(Path::new("/opt/foo/libbar.so"), b"INPUT(-lbar_real)\n")?;
    host.seed_file(
        Path::new("/opt/elf/libwith.so"),
        &elf_fixture(3, Some(b"libwith.so.1")),
    )?;
    host.seed_file(Path::new("/opt/elf/libwithout.so"), &elf_fixture(3, None))?;
    let mut imported = target("imp", TargetKind::SharedLibrary, &[]);
    imported.origin = TargetOrigin::Imported(ImportedVisibility::Local);
    imported
        .props
        .set("IMPORTED_LOCATION".into(), "/opt/imp/libimp.so".into());
    imported
        .props
        .set("IMPORTED_NO_SONAME".into(), "TRUE".into());
    model.add_target(imported)?;
    Ok((model, host))
}

fn untraced(text: &str) -> (String, bool) {
    (text.into(), true)
}

fn traced(text: &str) -> (String, bool) {
    (text.into(), false)
}

#[test]
fn shared_libraries_without_a_soname_are_linked_by_name() -> TestResult {
    let items = [
        "/usr/lib/x86_64-linux-gnu/libm.so",
        "/usr/lib/x86_64-linux-gnu/librt.a",
        "/opt/foo/libbar.so",
        "/usr/lib/x86_64-linux-gnu/libbaz.so",
        "/opt/elf/libwith.so",
        "/opt/elf/libwithout.so",
        "/nonexist/libmissing.so.1.2",
        "imp",
    ];
    let linked = link(true, &items, &[])?;
    assert_eq!(
        linked.libraries,
        [
            // A GNU ld script has no SONAME.
            untraced("-lm"),
            // Only shared library names qualify.
            traced("/usr/lib/x86_64-linux-gnu/librt.a"),
            untraced("-lbar"),
            // `libbaz.so -> libbaz.so.1` gives a guessed SONAME.
            traced("/usr/lib/x86_64-linux-gnu/libbaz.so"),
            traced("/opt/elf/libwith.so"),
            untraced("-lwithout"),
            // CMake cannot read a missing file, so it guesses no SONAME.
            untraced("-lmissing"),
            // An imported `SHARED` target with `IMPORTED_NO_SONAME`.
            untraced("-limp"),
        ]
    );
    // The linker searches the implicit directory without `-L`.
    assert_eq!(
        linked.library_paths,
        [
            untraced("-L/opt/foo"),
            untraced("-L/opt/elf"),
            untraced("-L/nonexist"),
            untraced("-L/opt/imp"),
        ]
    );
    // The full paths stay dependencies of the link step, in link order.
    let libraries: Vec<_> = linked
        .inputs
        .iter()
        .filter(|input| !input.ends_with(".o"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        libraries,
        [
            "/usr/lib/x86_64-linux-gnu/libm.so",
            "/usr/lib/x86_64-linux-gnu/librt.a",
            "/opt/foo/libbar.so",
            "/usr/lib/x86_64-linux-gnu/libbaz.so",
            "/opt/elf/libwith.so",
            "/opt/elf/libwithout.so",
            "/nonexist/libmissing.so.1.2",
            "/opt/imp/libimp.so",
        ]
    );
    // The full paths stay runtime path inputs.
    let command = &linked.command;
    assert!(
        command.contains("-Wl,-rpath,/opt/foo:/opt/elf:/nonexist:/opt/imp"),
        "{command}"
    );
    assert!(!command.contains("-rpath,/usr/lib"), "{command}");
    Ok(())
}

#[test]
fn library_paths_join_the_link_directories_once() -> TestResult {
    let items = [
        "/opt/foo/libbar.so",
        "/opt/foo/libqux.so",
        "/opt/elf/libwithout.so",
    ];
    let linked = link(true, &items, &["/opt/elf"])?;
    assert_eq!(
        linked.libraries,
        [untraced("-lbar"), untraced("-lqux"), untraced("-lwithout")]
    );
    // A `LINK_DIRECTORIES` entry keeps its place and backtrace.
    assert_eq!(
        linked.library_paths,
        [traced("-L/opt/elf"), untraced("-L/opt/foo")]
    );
    Ok(())
}

#[test]
fn full_paths_stay_without_uses_path_when_no_soname() -> TestResult {
    let linked = link(false, &["/usr/lib/x86_64-linux-gnu/libm.so", "imp"], &[])?;
    assert_eq!(
        linked.libraries,
        [
            traced("/usr/lib/x86_64-linux-gnu/libm.so"),
            traced("/opt/imp/libimp.so"),
        ]
    );
    assert!(linked.library_paths.is_empty());
    Ok(())
}

#[test]
fn library_directories_precede_conflicting_directories() -> TestResult {
    for conflict in ["/opt/other/libbar.a", "/opt/other/libbar.so"] {
        let linked = link_with(
            true,
            &["/opt/foo/libbar.so"],
            &["/opt/other", "/opt/elf"],
            |_, host| Ok(host.seed_file(Path::new(conflict), b"")?),
        )?;
        // `/opt/other` holds another `bar` library, so the directory of
        // `/opt/foo/libbar.so` comes first.
        assert_eq!(
            linked.library_paths,
            [
                untraced("-L/opt/foo"),
                traced("-L/opt/other"),
                traced("-L/opt/elf"),
            ],
            "{conflict}"
        );
    }
    // Without a conflict, the directory follows the `LINK_DIRECTORIES`.
    let linked = link(true, &["/opt/foo/libbar.so"], &["/opt/other", "/opt/elf"])?;
    assert_eq!(
        linked.library_paths,
        [
            traced("-L/opt/other"),
            traced("-L/opt/elf"),
            untraced("-L/opt/foo"),
        ]
    );
    Ok(())
}

#[test]
fn library_directories_precede_directories_of_build_outputs() -> TestResult {
    let linked = link_with(
        true,
        &["/opt/foo/libbar.so"],
        &["/work/build"],
        |model, _| {
            // The build creates `/work/build/libbar.so`, which is not on disk.
            model.add_target(target("bar", TargetKind::SharedLibrary, &["main.c"]))?;
            Ok(())
        },
    )?;
    assert_eq!(
        linked.library_paths,
        [untraced("-L/opt/foo"), traced("-L/work/build")]
    );
    Ok(())
}

#[test]
fn library_directories_skip_only_link_directories() -> TestResult {
    let linked = link_with(true, &["/opt/foo/libbar.so"], &[], |model, _| {
        model.global.props.set(
            "CMAKE_C_STANDARD_LINK_DIRECTORIES".into(),
            "/opt/foo".into(),
        );
        Ok(())
    })?;
    // A standard directory does not replace the directory of the library.
    let paths: Vec<_> = linked
        .library_paths
        .iter()
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(paths, ["-L/opt/foo", "-L/opt/foo"]);
    Ok(())
}

#[test]
fn link_library_features_decorate_the_library_name() -> TestResult {
    let features = |model: &mut ProjectModel| {
        for (name, value) in [
            ("CMAKE_C_LINK_LIBRARY_USING_WHOLE_ARCHIVE_SUPPORTED", "TRUE"),
            (
                "CMAKE_C_LINK_LIBRARY_USING_WHOLE_ARCHIVE",
                "LINKER:--push-state,--whole-archive;<LINK_ITEM>;LINKER:--pop-state",
            ),
            ("CMAKE_C_LINK_LIBRARY_USING_ITEMS_SUPPORTED", "TRUE"),
            (
                "CMAKE_C_LINK_LIBRARY_USING_ITEMS",
                "NAME{name=<LIBRARY>,item=<LIB_ITEM>,link=<LINK_ITEM>}PATH{path=<LIBRARY>}",
            ),
            ("CMAKE_C_LINKER_WRAPPER_FLAG", "-Wl,"),
            ("CMAKE_C_LINKER_WRAPPER_FLAG_SEP", ","),
        ] {
            model.global.props.set(name.into(), value.into());
        }
    };
    let linked = link_with(
        true,
        &[
            "$<LINK_LIBRARY:WHOLE_ARCHIVE,/opt/foo/libbar.so>",
            "$<LINK_LIBRARY:ITEMS,/opt/elf/libwithout.so>",
            "$<LINK_LIBRARY:ITEMS,imp>",
        ],
        &[],
        |model, _| {
            features(model);
            Ok(())
        },
    )?;
    assert_eq!(
        linked.libraries,
        [
            traced("-Wl,--push-state,--whole-archive"),
            // `AddUserItem` decorates the name and drops the backtrace.
            untraced("-lbar"),
            traced("-Wl,--pop-state"),
            untraced("name=without,item=libwithout.so,link=-lwithout"),
            untraced("name=imp,item=libimp.so,link=-limp"),
        ]
    );
    assert_eq!(
        linked.library_paths,
        [
            untraced("-L/opt/foo"),
            untraced("-L/opt/elf"),
            untraced("-L/opt/imp"),
        ]
    );
    // The full paths stay dependencies and runtime path inputs.
    let libraries: Vec<_> = linked
        .inputs
        .iter()
        .filter(|input| !input.ends_with(".o"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        libraries,
        [
            "/opt/foo/libbar.so",
            "/opt/elf/libwithout.so",
            "/opt/imp/libimp.so"
        ]
    );
    let command = &linked.command;
    assert!(
        command.contains("-Wl,-rpath,/opt/foo:/opt/elf:/opt/imp"),
        "{command}"
    );
    Ok(())
}

#[test]
fn static_libraries_keep_library_paths() -> TestResult {
    let (mut model, host) = linux(true)?;
    let mut archive = target("arc", TargetKind::StaticLibrary, &["main.c"]);
    archive.usage.link_libraries = Some(vec![link_item("/opt/foo/libbar.so")]);
    model.add_target(archive)?;
    let result = resolve(&model, &host, &[])?;
    let link = result
        .targets
        .iter()
        .find(|target| target.metadata.name == "arc")
        .and_then(|target| target.link.as_ref())
        .ok_or("Expected an archive step.")?;
    // `CheckSharedLibNoSOName` applies only to link steps.
    let texts: Vec<_> = link
        .fragments
        .iter()
        .map(|fragment| fragment.text.value.to_string())
        .collect();
    assert_eq!(texts, ["/opt/foo/libbar.so"]);
    Ok(())
}
