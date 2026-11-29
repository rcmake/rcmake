//! Build with a recording compiler that checks the PCH database at the start of each compile.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rcmake_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, ReadRange, RunRequest,
    WriteMode, path::from_native,
};
use rcmake_model::{
    BT, DirId, GeneratorKind, ProjectModel, Target, TargetKind, TargetOrigin, UsageField,
};

const COMPILER: &[u8] = br#"#!/bin/sh
set -eu

if [ "${1:-}" = link ]; then
    mkdir -p "$(dirname "$2")"
    touch "$2"
    case "$2" in
        *provider*) printf '%s\n' provider-linked > linked ;;
    esac
    exit 0
fi

mode=plain
source=
for arg do
    case "$arg" in
        /Fo*) obj=${arg#/Fo} ;;
        /Fd*) pdb=${arg#/Fd} ;;
        /Fp*) pch=${arg#/Fp} ;;
        /Yc*) mode=create ;;
        /Yu*) mode=use ;;
        *.c) source=$arg ;;
    esac
done

case "$mode:$source" in
    use:*/provider.c)
        sleep 0.1
        printf '%s\n' provider-complete > "$pdb"
        printf '%s\n' provider-idb > "${pdb%.pdb}.idb"
        ;;
    use:*)
        test "$(cat linked)" = provider-linked
        test "$(cat "${pdb%.pdb}.idb")" = provider-idb
        attempt=0
        until mkdir "$pdb.recording-lock" 2>/dev/null; do
            attempt=$((attempt + 1))
            test "$attempt" -lt 30
            sleep 0.02
        done
        trap 'rmdir "$pdb.recording-lock"' EXIT
        grep -qx provider-complete "$pdb"
        printf '%s\n' "${source##*/}" >> "$pdb"
        printf '%s\n' "${source##*/}" >> consumers.log
        ;;
    create:*)
        mkdir -p "$(dirname "$pch")" "$(dirname "$pdb")"
        touch "$pch"
        printf '%s\n' pch-only > "$pdb"
        ;;
esac
mkdir -p "$(dirname "$obj")"
touch "$obj"
"#;

struct Temp<'a>(&'a NativeHost, PathBuf);

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        let _ = self.0.remove_dir_all(&self.1);
    }
}

fn run(host: &NativeHost, cwd: &Path, program: &str, args: &[&str]) -> Result<String, String> {
    let output = host
        .run(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.into(),
                    args: args.iter().map(|&arg| arg.into()).collect(),
                }],
                cwd: cwd.into(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(30)),
                tee: false,
                default_error_mode: false,
            },
            &mut |_, _| {},
        )
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.results == [ProcessResult::Exited(0)] {
        Ok(stdout.into_owned())
    } else {
        Err(format!(
            "{program} {args:?} returned {:?}.\n{stdout}\n{}",
            output.results,
            String::from_utf8_lossy(&output.stderr),
        ))
    }
}

fn generate(
    host: &NativeHost,
    root: &Path,
    build: &Path,
    kind: GeneratorKind,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = root.join("src");
    let binary = root.join("recording-compiler");
    host.create_dir_all(&source.join("sub"))?;
    host.create_dir_all(&build.join("sub"))?;
    for script in ["cmake_install.cmake", "sub/cmake_install.cmake"] {
        host.write(&build.join(script), b"", WriteMode::Truncate)?;
    }
    host.write(&binary, COMPILER, WriteMode::Truncate)?;
    run(
        host,
        root,
        "chmod",
        &["+x", binary.to_str().ok_or("compiler path")?],
    )?;
    for file in ["provider.c", "first.c", "third.c", "sub/second.c"] {
        host.write(&source.join(file), b"", WriteMode::Truncate)?;
    }

    let mut model = ProjectModel::default();
    model.generator = Some(kind);
    model.set_root_dirs(from_native(&source), from_native(build));
    for (key, value) in [
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER", binary.to_str().ok_or("compiler path")?),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
        ("CMAKE_COMMAND", env!("CARGO_BIN_EXE_rcmake")),
        ("CMAKE_LINK_PCH", "ON"),
        ("CMAKE_SKIP_INSTALL_RULES", "ON"),
        ("CMAKE_PCH_COPY_COMPILE_PDB", "ON"),
        ("CMAKE_PCH_EXTENSION", ".pch"),
        ("CMAKE_C_OUTPUT_EXTENSION", ".obj"),
        ("CMAKE_C_FLAGS", "/Zi"),
        (
            "CMAKE_C_COMPILE_OBJECT",
            "<CMAKE_C_COMPILER> <FLAGS> /Fo<OBJECT> /Fd<TARGET_COMPILE_PDB> -c <SOURCE>",
        ),
        (
            "CMAKE_C_COMPILE_OPTIONS_CREATE_PCH",
            "/Yc<PCH_HEADER>;/FI<PCH_HEADER>;/Fp<PCH_FILE>",
        ),
        (
            "CMAKE_C_COMPILE_OPTIONS_USE_PCH",
            "/Yu<PCH_HEADER>;/FI<PCH_HEADER>;/Fp<PCH_FILE>",
        ),
        (
            "CMAKE_C_ARCHIVE_CREATE",
            "<CMAKE_C_COMPILER> link <TARGET> <OBJECTS>",
        ),
        ("CMAKE_C_ARCHIVE_FINISH", ""),
        (
            "CMAKE_C_LINK_EXECUTABLE",
            "<CMAKE_C_COMPILER> link <TARGET> <OBJECTS>",
        ),
    ] {
        model.global.props.set(key.into(), value.into());
    }
    let sub = model.add_directory(
        DirId::ROOT,
        from_native(&source.join("sub")),
        from_native(&build.join("sub")),
        Default::default(),
    )?;
    for (dir, name, source, kind) in [
        (
            DirId::ROOT,
            "provider",
            "provider.c",
            TargetKind::StaticLibrary,
        ),
        (DirId::ROOT, "first", "first.c", TargetKind::Executable),
        (sub, "second", "second.c", TargetKind::Executable),
        (DirId::ROOT, "third", "third.c", TargetKind::Executable),
    ] {
        let mut target = Target::new(
            name.into(),
            kind,
            TargetOrigin::Normal,
            dir,
            Default::default(),
            Default::default(),
        );
        target
            .sources
            .push(BT::new(source.into(), Default::default()));
        let (key, pdb_dir) = if name == "provider" {
            target.usage.push(
                UsageField::PrecompileHeaders,
                BT::new("<stddef.h>".into(), Default::default()),
            );
            ("COMPILE_PDB_NAME", "provider")
        } else {
            ("PRECOMPILE_HEADERS_REUSE_FROM", "provider")
        };
        target.props.set(key.into(), pdb_dir.into());
        let pdb_dir = match name {
            "provider" => build.join("symbols"),
            "first" => build.join("shared"),
            _ => build.join("sub/../shared"),
        };
        target
            .props
            .set("COMPILE_PDB_OUTPUT_DIRECTORY".into(), from_native(&pdb_dir));
        if name == "second" {
            target.usage.push(
                UsageField::CompileOptions,
                BT::new("/ZI".into(), Default::default()),
            );
        }
        model.add_target(target)?;
    }
    let result = rcmake_resolve::resolve(&model, host, &[])?;
    match kind {
        GeneratorKind::Ninja => {
            rcmake_gen_ninja::generate_single_config_with_model(&result, host, build, &model)?
        }
        GeneratorKind::UnixMakefiles => {
            rcmake_gen_make::generate_with_model(&result, host, build, &model)?
        }
        GeneratorKind::NMakeMakefiles => {
            rcmake_gen_make::generate_nmake_with_model(&result, host, build, &model)?
        }
        _ => return Err("The test requires a Ninja or Makefile generator.".into()),
    }
    Ok(())
}

#[test]
fn pch_database_is_shared_and_restored_for_standalone_and_parallel_builds()
-> Result<(), Box<dyn std::error::Error>> {
    let host = NativeHost::new()?;
    let temp = run(
        &host,
        Path::new("/tmp"),
        "mktemp",
        &["-d", "/tmp/rcmake-pch-reuse.XXXXXXXX"],
    )?;
    let root = Temp(&host, temp.trim().into());

    let nmake = root.1.join("nmake");
    generate(&host, &root.1, &nmake, GeneratorKind::NMakeMakefiles)?;
    let read_manifest = |build: &Path, path: &str| -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(host.read(
            &build.join(path),
            ReadRange::All { limit: 100_000 },
        )?)?)
    };
    let dispatch = read_manifest(&nmake, "CMakeFiles/Makefile2")?;
    let mut copies = dispatch.lines().filter(|line| {
        line.starts_with("CMakeFiles/rcmake-pch-pdb-") && line.contains(".dir/all:")
    });
    let copy = copies
        .next()
        .and_then(|line| line.split_once(':'))
        .map(|(name, _)| name)
        .ok_or("Missing the NMake PDB copy rule.")?;
    assert!(copies.next().is_none(), "{dispatch}");
    for target in [
        "CMakeFiles/first.dir/all:",
        "sub/CMakeFiles/second.dir/all:",
        "CMakeFiles/third.dir/all:",
    ] {
        assert!(
            dispatch
                .lines()
                .any(|line| line.starts_with(target) && line.contains(copy)),
            "{dispatch}",
        );
    }

    for (generator, program) in [
        (GeneratorKind::Ninja, "ninja"),
        (GeneratorKind::UnixMakefiles, "make"),
    ] {
        if run(&host, &root.1, program, &["--version"]).is_err() {
            continue;
        }
        for (case, requested, consumers) in [
            ("standalone", &["second"][..], &["second"][..]),
            ("parallel", &[][..], &["first", "second", "third"][..]),
        ] {
            let build = root.1.join(format!("{program}-{case}"));
            generate(&host, &root.1, &build, generator)?;
            let name = "Copy the compiler program database";
            let args = [&["-j", "8"][..], requested].concat();
            let first = run(&host, &build, program, &args)?;
            if generator == GeneratorKind::Ninja {
                assert_eq!(first.matches(name).count(), 1, "{first}");
                let manifest = read_manifest(&build, "build.ninja")?;
                let (inputs, order) = manifest
                    .lines()
                    .filter_map(|line| line.split_once(": CUSTOM_COMMAND "))
                    .find(|(outputs, _)| outputs.contains("shared/provider.pdb"))
                    .and_then(|(_, inputs)| inputs.split_once(" || "))
                    .ok_or("Missing the Ninja copy rule with order-only inputs.")?;
                assert_eq!(order, "libprovider.a");
                assert!(!inputs.split_whitespace().any(|input| input == order));
            }
            let read = |path: &str| host.read(&build.join(path), ReadRange::All { limit: 1_000 });
            let log = read("consumers.log")?;
            assert_eq!(log.split(|&b| b == b'\n').count(), consumers.len() + 1);
            let check_markers = || -> Result<(), Box<dyn std::error::Error>> {
                let pdb = read("shared/provider.pdb")?;
                let mut actual: Vec<_> = std::str::from_utf8(&pdb)?.lines().collect();
                actual.sort_unstable();
                let names: Vec<_> = consumers.iter().map(|name| format!("{name}.c")).collect();
                let mut expected: Vec<_> = names.iter().map(String::as_str).collect();
                expected.push("provider-complete");
                expected.sort_unstable();
                assert_eq!(actual, expected, "{program} {case}");
                assert_eq!(read("shared/provider.idb")?, b"provider-idb\n");
                Ok(())
            };
            check_markers()?;
            let pdb_path = build.join("shared/provider.pdb");
            let first_mtime = host.metadata(&pdb_path, Follow::Yes)?.mtime;
            let second = run(&host, &build, program, &args)?;
            assert_eq!(second.matches(name).count(), 0, "{second}");
            assert_eq!(host.metadata(&pdb_path, Follow::Yes)?.mtime, first_mtime);
            assert_eq!(read("consumers.log")?, log);

            // Some Make versions compare file timestamps in whole seconds.
            if generator == GeneratorKind::UnixMakefiles {
                host.sleep(Duration::from_secs(1));
            }
            host.remove_file(&pdb_path)?;
            let repair = run(&host, &build, program, &args)?;
            if generator == GeneratorKind::Ninja {
                assert_eq!(repair.matches(name).count(), 1, "{repair}");
            }
            check_markers()?;
            let repaired = read("consumers.log")?;
            assert_eq!(repaired.len(), log.len() * 2);
        }
    }
    Ok(())
}
