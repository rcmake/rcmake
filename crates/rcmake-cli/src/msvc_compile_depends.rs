//! Capture MSVC include paths while running a compiler command.

use std::io::ErrorKind;

use rcmake_base::{BString, codepage, path_lex::Lexical};
use rcmake_host::{
    CommandSpec, Host, Input, Output, ProcessResult, RunRequest, Stream, WriteMode, path,
};

use crate::{emit_cli_error, resolve_cli_path};

pub(crate) fn run(args: &[BString], host: &dyn Host) -> i32 {
    match compile(args, host) {
        Ok(code) => code,
        Err(error) => {
            emit_cli_error(host, error);
            1
        }
    }
}

fn compile(args: &[BString], host: &dyn Host) -> Result<i32, String> {
    let mut parts = args.splitn(2, |arg| arg == b"--");
    let options = parts.next().unwrap_or_default();
    let Some((program, arguments)) = parts.next().and_then(<[_]>::split_first) else {
        return Err("Expected -- followed by a compiler command.".into());
    };
    if program.is_empty() {
        return Err("The compiler command is empty.".into());
    }
    let option = |name: &[u8]| options.iter().rev().find_map(|arg| arg.strip_prefix(name));
    let depfile = option(b"--dep-file=")
        .filter(|value| !value.is_empty())
        .ok_or("Expected a path in --dep-file.")?;
    let cwd = resolve_cli_path(host, option(b"--working-dir=").unwrap_or(b"."));
    let prefix = option(b"--filter-prefix=")
        .filter(|value| !value.is_empty())
        .unwrap_or(b"Note: including file: ");
    let code_page = if matches!(host.system().sysname.as_slice(), b"Windows" | b"Windows_NT") {
        rcmake_host::codepage::console_output_code_page(host).unwrap_or(codepage::UTF8)
    } else {
        codepage::UTF8
    };
    let prefix = std::str::from_utf8(prefix)
        .ok()
        .map(str::to_owned)
        .or_else(|| codepage::decode(prefix, code_page))
        .ok_or("Cannot decode the compiler include prefix.")?;
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: program.clone(),
            args: arguments.to_vec(),
        }],
        cwd: cwd.clone(),
        env: host.env_all(),
        stdin: Input::Inherit,
        stdout: Output::Capture,
        stderr: Output::Stream,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    let depfile = cwd.join(path::to_native(depfile));
    let remove_stale_depfile = || {
        if let Err(error) = host.remove_file(&depfile)
            && error.kind != ErrorKind::NotFound
        {
            return Err(format!(
                "Cannot remove the compiler dependency file. {error}"
            ));
        }
        Ok(())
    };
    let output =
        match host.run_bounded_streaming(&request, 16 * 1024 * 1024, &mut |stream, bytes| {
            host.write_out(stream, bytes)
        }) {
            Ok(output) => output,
            Err(error) => {
                remove_stale_depfile()?;
                return Err(format!("Cannot run {program}. {error}"));
            }
        };
    let mut contents = Vec::new();
    for line in output.stdout.split_inclusive(|&byte| byte == b'\n') {
        if let Some(decoded) =
            codepage::decode(line, code_page).or_else(|| codepage::decode(line, codepage::UTF8))
            && let Some(header) = decoded.strip_prefix(&prefix)
        {
            let header = header.trim();
            if !header.is_empty() {
                contents.extend_from_slice(&Lexical::new(header.as_bytes()).normalize());
                contents.push(b'\n');
            }
        } else {
            host.write_out(Stream::Stdout, line);
        }
    }
    let status = output.results.first();
    if status != Some(&ProcessResult::Exited(0)) {
        remove_stale_depfile()?;
        return match status {
            Some(ProcessResult::Exited(code)) => Ok(*code),
            Some(ProcessResult::SpawnFailed(error)) => {
                Err(format!("Cannot run {program}. {error}"))
            }
            Some(ProcessResult::TimedOut) => Err(format!("The compiler {program} timed out.")),
            Some(ProcessResult::Signaled(signal)) => Ok(128 + signal),
            None => Err(format!("The compiler {program} returned no status.")),
        };
    }
    host.write(&depfile, &contents, WriteMode::Truncate)
        .map_err(|error| format!("Cannot write the compiler dependency file. {error}"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use rcmake_host::{Follow, PureHost, ReadRange, RunOutput};

    use super::*;
    use crate::make_depends;

    #[test]
    fn saves_english_and_localized_includes_for_the_nmake_scan()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        for (page, raw_prefix, prefix, header) in [
            (
                65001,
                b"Note: including file: ".as_slice(),
                "Note: including file: ",
                "value!.h",
            ),
            (
                850,
                b"Remarque\xff: inclusion du fichier\xff: ",
                "Remarque\u{a0}: inclusion du fichier\u{a0}: ",
                "valué.h",
            ),
            (
                858,
                b"Remarque\xff: inclusion du fichier\xff: ",
                "Remarque\u{a0}: inclusion du fichier\u{a0}: ",
                "value€.h",
            ),
        ] {
            let host = Arc::new(PureHost::new(root.into(), root.join("rcmake")));
            let mut system = host.system();
            system.sysname = "Windows".into();
            host.set_system(system)?;
            host.create_dir_all(root)?;
            let header_path = rcmake_host::path::from_native_cmake(&root.join(header));
            let mut stdout = b"Compiling main.cpp\r\n".to_vec();
            stdout.extend_from_slice(raw_prefix);
            stdout.extend_from_slice(b"  ");
            stdout.extend(
                codepage::encode(std::str::from_utf8(&header_path)?, page)
                    .ok_or("Cannot encode the test path.")?,
            );
            stdout.extend_from_slice(b" \r\n");
            stdout.extend_from_slice(raw_prefix);
            stdout.extend_from_slice(b" include/../other header.h\r\n");
            host.set_command_handler(move |_, request, _| {
                let command = &request.pipeline[0];
                if command.program == "cmd" {
                    return Ok(RunOutput {
                        stdout: format!("Active code page: {page}\r\n").into_bytes(),
                        results: vec![ProcessResult::Exited(0)],
                        ..RunOutput::default()
                    });
                }
                assert_eq!(request.timeout, None);
                assert_eq!(command.program, "cl");
                assert_eq!(command.args, [BString::from("/showIncludes")]);
                Ok(RunOutput {
                    stdout: stdout.clone(),
                    stderr: b"compiler diagnostic\r\n".to_vec(),
                    results: vec![ProcessResult::Exited(0)],
                })
            })?;
            let args = [
                BString::from("--dep-file=main.cpp.obj.d"),
                format!("--filter-prefix={prefix}").into(),
                "--compiler-type=msvc".into(),
                "--showIncludes".into(),
                "--".into(),
                "cl".into(),
                "/showIncludes".into(),
            ];
            assert_eq!(run(&args, host.as_ref()), 0);
            let events = host.events();
            let output = |stream| {
                events
                    .iter()
                    .filter(|event| event.stream == stream)
                    .flat_map(|event| event.bytes.iter().copied())
                    .collect::<Vec<_>>()
            };
            assert_eq!(output(Stream::Stdout), b"Compiling main.cpp\r\n");
            assert_eq!(output(Stream::Stderr), b"compiler diagnostic\r\n");
            assert_eq!(
                host.read(&root.join("main.cpp.obj.d"), ReadRange::All { limit: 4096 })?,
                [header_path.as_slice(), b"\nother header.h\n"].concat()
            );
            host.seed_file(
                &root.join("DependInfo.cmake"),
                b"set(CMAKE_DEPENDS_DEPENDENCY_FILES main.cpp main.cpp.obj msvc main.cpp.obj.d)\n",
            )?;
            let scan_args =
                ["NMake Makefiles", ".", ".", ".", ".", "DependInfo.cmake"].map(BString::from);
            assert_eq!(make_depends::run(&scan_args, host.clone()), 0);
            let rules = host.read(
                &root.join("compiler_depend.make"),
                ReadRange::All { limit: 4096 },
            )?;
            assert!(String::from_utf8(rules)?.contains(&format!(
                "main.cpp.obj: main.cpp\nmain.cpp.obj: {header}\nmain.cpp.obj: \"other header.h\"\n"
            )));
        }
        Ok(())
    }

    #[test]
    fn removes_the_stale_depfile_after_a_compiler_failure() -> Result<(), Box<dyn std::error::Error>>
    {
        let host = PureHost::default();
        host.set_command_handler(|_, _, _| {
            Ok(RunOutput {
                stdout: b"Note: including file: value.h\ncompilation failed\xff".to_vec(),
                stderr: b"compiler error\n".to_vec(),
                results: vec![ProcessResult::Exited(23)],
            })
        })?;
        let args = ["--dep-file=main.obj.d", "--", "cl"].map(BString::from);
        let depfile = host.initial_cwd().join("main.obj.d");
        host.seed_file(&depfile, b"stale.h\n")?;
        assert_eq!(run(&args, &host), 23);
        assert_eq!(
            host.metadata(&depfile, Follow::No).unwrap_err().kind,
            ErrorKind::NotFound
        );
        let events = host.events();
        assert!(events.iter().any(
            |event| event.stream == Stream::Stdout && event.bytes == b"compilation failed\xff"
        ));
        assert!(
            events
                .iter()
                .any(|event| event.stream == Stream::Stderr && event.bytes == b"compiler error\n")
        );
        host.set_command_handler(|_, _, _| {
            Ok(RunOutput {
                results: vec![ProcessResult::SpawnFailed(rcmake_host::HostError::from_io(
                    ErrorKind::NotFound.into(),
                    None,
                ))],
                ..RunOutput::default()
            })
        })?;
        host.seed_file(&depfile, b"stale.h\n")?;
        assert_eq!(run(&args, &host), 1);
        assert_eq!(
            host.metadata(&depfile, Follow::No).unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_ne!(run(&args[..1], &host), 0);
        assert_ne!(run(&args[..2], &host), 0);
        Ok(())
    }
}
