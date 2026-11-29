//! Native IDE builds of `try_compile` probe projects.
//!
//! For a C# probe, CMake writes the probe project with the IDE generator of
//! the session and builds it with the native build tool. The generator
//! crates sit above this crate, so the command-line driver installs the
//! backend as session data.

use std::path::Path;
use std::sync::Arc;

use rcmake_host::{CommandSpec, Host};
use rcmake_model::ProjectModel;
use rcmake_resolve::GenerationResult;

/// One `try_compile` probe project that an IDE backend writes and builds.
pub struct IdeProbeRequest<'a> {
    /// Probe model. `CMAKE_SUPPRESS_REGENERATION` is on in its top directory.
    pub model: &'a ProjectModel,
    /// Resolution of `model` for the IDE flavor of the generator.
    pub result: &'a GenerationResult,
    /// Host that writes the project files.
    pub host: &'a dyn Host,
    /// Binary directory of the probe project.
    pub directory: &'a Path,
    /// `CMAKE_PROJECT_NAME` of the probe project.
    pub project_name: &'a [u8],
    /// `CMAKE_MAKE_PROGRAM` of the probe project. It is empty when not set.
    pub make_program: &'a [u8],
    /// `CMAKE_VS_PLATFORM_NAME` of the probe project. It is empty when not set.
    pub platform: &'a [u8],
    /// Configuration to build.
    pub config: &'a [u8],
    /// Target to build. Without a target, the backend builds all targets.
    pub target: Option<&'a [u8]>,
}

/// Writes the native project files of a probe and plans its build.
pub trait IdeProbeBackend: Send + Sync {
    /// Write the project files of the probe and return the build processes
    /// in run order. Each process runs in the probe binary directory.
    ///
    /// # Errors
    ///
    /// Returns a message when the backend cannot write the project files or
    /// plan the build.
    fn prepare(&self, request: &IdeProbeRequest<'_>) -> Result<Vec<CommandSpec>, String>;
}

/// Session data with the backend that builds C# probe projects for an IDE
/// generator.
#[derive(Clone)]
pub struct IdeProbeHook(pub Arc<dyn IdeProbeBackend>);

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use rcmake_base::BString;
    use rcmake_host::{CommandSpec, Host, ProcessResult, PureHost, ReadRange, RunOutput, Stream};
    use rcmake_model::{DirId, GeneratorKind, VsVersion};

    use super::{IdeProbeBackend, IdeProbeHook, IdeProbeRequest};

    const DRIVE: &str = if cfg!(windows) { "C:" } else { "" };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Debug, PartialEq, Eq)]
    struct Seen {
        suppress_regeneration: Option<BString>,
        ide_facts: bool,
        make_program: BString,
        config: BString,
        target: Option<BString>,
        directory: PathBuf,
    }

    struct Recorder(Arc<Mutex<Vec<Seen>>>);

    impl IdeProbeBackend for Recorder {
        fn prepare(&self, request: &IdeProbeRequest<'_>) -> Result<Vec<CommandSpec>, String> {
            let seen = Seen {
                suppress_regeneration: request
                    .model
                    .dir(DirId::ROOT)
                    .vars
                    .get(b"CMAKE_SUPPRESS_REGENERATION")
                    .cloned(),
                ide_facts: request
                    .result
                    .targets
                    .iter()
                    .any(|target| target.ide.is_some()),
                make_program: request.make_program.into(),
                config: request.config.into(),
                target: request.target.map(BString::from),
                directory: request.directory.to_path_buf(),
            };
            self.0.lock().map_err(|error| error.to_string())?.push(seen);
            Ok(vec![CommandSpec {
                program: "MSBuild.exe".into(),
                args: vec!["app.csproj".into(), "/v:n".into()],
            }])
        }
    }

    struct Outcome {
        result: String,
        seen: Vec<Seen>,
        commands: Vec<String>,
    }

    /// A probe project with a C# library. `CMakeCSharpCompiler.cmake` sets
    /// the source file extensions in a real probe.
    const CSHARP_PROBE: &str =
        "set(CMAKE_CSharp_SOURCE_FILE_EXTENSIONS cs)\nadd_library(app SHARED app.cs)\n";

    /// Run `try_compile(PROJECT)` with a Visual Studio generator, the given
    /// enabled languages of the parent, the given targets of the probe
    /// project, and a build tool that exits with `exit`.
    fn run_probe(languages: &str, targets: &str, exit: i32) -> TestResult<Outcome> {
        run_probe_config(languages, targets, exit, "")
    }

    fn run_probe_config(
        languages: &str,
        targets: &str,
        exit: i32,
        config: &str,
    ) -> TestResult<Outcome> {
        let host = Arc::new(PureHost::default());
        let commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&commands);
        host.set_command_handler(move |_, request, _| {
            if let Some(command) = request.pipeline.first() {
                let line = std::iter::once(command.program.to_string())
                    .chain(command.args.iter().map(ToString::to_string))
                    .collect::<Vec<_>>()
                    .join(" ");
                if let Ok(mut guard) = record.lock() {
                    guard.push(line);
                }
            }
            Ok(RunOutput {
                stdout: b"msbuild output\n".to_vec(),
                results: vec![ProcessResult::Exited(exit)],
                ..RunOutput::default()
            })
        })?;
        let root = PathBuf::from(format!("{DRIVE}/work"));
        host.seed_file(
            &root.join("child/CMakeLists.txt"),
            format!("cmake_minimum_required(VERSION 4.5)\nproject(Child NONE)\n{targets}")
                .as_bytes(),
        )?;
        for name in ["app.c", "app.cs"] {
            host.seed_file(&root.join("child").join(name), b"")?;
        }
        host.seed_file(
            &root.join("CMakeLists.txt"),
            format!(
                "cmake_minimum_required(VERSION 4.5)\n\
                 set(CMAKE_MAKE_PROGRAM \"{DRIVE}/vs/MSBuild.exe\")\n\
                 set(CMAKE_TRY_COMPILE_CONFIGURATION \"{config}\")\n\
                 try_compile(OK PROJECT Child SOURCE_DIR \"{DRIVE}/work/child\" \
                 BINARY_DIR \"{DRIVE}/work/child-build\" TARGET app OUTPUT_VARIABLE out NO_LOG)\n\
                 file(WRITE \"{DRIVE}/work/result.txt\" \"${{OK}}\\n${{out}}\")\n"
            )
            .as_bytes(),
        )?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut interp = super::super::tests::interpreter(host.clone(), &root)?;
        interp.add_session_data(IdeProbeHook(Arc::new(Recorder(Arc::clone(&seen)))));
        {
            let mut cx = interp.cx();
            let model = cx.project();
            model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
            model
                .global
                .props
                .set("ENABLED_LANGUAGES".into(), languages.into());
        }
        let outcome = interp.run_configure(&root, &root.join("build"), &[]);
        assert_eq!(
            outcome.exit_code,
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        let result = host.read(&root.join("result.txt"), ReadRange::All { limit: 1 << 20 })?;
        let seen = std::mem::take(&mut *seen.lock().map_err(|error| error.to_string())?);
        let commands = commands.lock().map_err(|error| error.to_string())?.clone();
        Ok(Outcome {
            result: String::from_utf8_lossy(&result).into_owned(),
            seen,
            commands,
        })
    }

    #[test]
    fn csharp_probe_builds_through_the_ide_backend() -> TestResult {
        let outcome = run_probe("CSharp", CSHARP_PROBE, 0)?;
        assert_eq!(
            outcome.seen,
            [Seen {
                suppress_regeneration: Some("1".into()),
                ide_facts: true,
                make_program: format!("{DRIVE}/vs/MSBuild.exe").into(),
                config: "Debug".into(),
                target: Some("app".into()),
                directory: Path::new(&format!("{DRIVE}/work/child-build")).to_path_buf(),
            }]
        );
        // The backend command is the only process, so nothing compiled in-process.
        assert_eq!(outcome.commands, ["MSBuild.exe app.csproj /v:n"]);
        assert!(outcome.result.starts_with("TRUE\n"), "{}", outcome.result);
        assert!(
            outcome
                .result
                .contains("Run Build Command(s): MSBuild.exe app.csproj /v:n\n"),
            "{}",
            outcome.result
        );
        assert!(
            outcome.result.contains("msbuild output\n"),
            "{}",
            outcome.result
        );
        Ok(())
    }

    #[test]
    fn failed_native_build_fails_the_csharp_probe() -> TestResult {
        let outcome = run_probe("CSharp", CSHARP_PROBE, 1)?;
        assert_eq!(outcome.seen.len(), 1);
        assert_eq!(outcome.commands, ["MSBuild.exe app.csproj /v:n"]);
        assert!(outcome.result.starts_with("FALSE\n"), "{}", outcome.result);
        assert!(
            outcome.result.contains("msbuild output\n"),
            "{}",
            outcome.result
        );
        Ok(())
    }

    #[test]
    fn probe_without_csharp_builds_in_process() -> TestResult {
        let outcome = run_probe("C", "add_custom_target(app)\n", 0)?;
        assert!(outcome.seen.is_empty(), "{:?}", outcome.seen);
        assert!(outcome.commands.is_empty(), "{:?}", outcome.commands);
        assert!(outcome.result.starts_with("TRUE\n"), "{}", outcome.result);
        Ok(())
    }

    /// The probe inherits `CSharp` in `ENABLED_LANGUAGES` from a
    /// `project(Foo C CXX CSharp)` parent. Only a probe target that
    /// compiles C# selects the IDE backend.
    #[test]
    fn only_a_csharp_target_of_a_mixed_parent_selects_the_ide_backend() -> TestResult {
        let utility = run_probe("C;CXX;CSharp", "add_custom_target(app)\n", 0)?;
        assert!(utility.seen.is_empty(), "{:?}", utility.seen);
        assert!(utility.commands.is_empty(), "{:?}", utility.commands);
        assert!(utility.result.starts_with("TRUE\n"), "{}", utility.result);

        let native = run_probe("C;CXX;CSharp", "add_library(app SHARED app.c)\n", 0)?;
        assert!(native.seen.is_empty(), "{:?}", native.seen);
        assert!(
            !native.commands.iter().any(|line| line.contains("MSBuild")),
            "{:?}",
            native.commands
        );

        let csharp = run_probe("C;CXX;CSharp", CSHARP_PROBE, 0)?;
        assert_eq!(csharp.seen.len(), 1, "{:?}", csharp.seen);
        assert_eq!(csharp.commands, ["MSBuild.exe app.csproj /v:n"]);
        Ok(())
    }

    #[test]
    fn only_the_selected_configuration_can_route_a_probe_to_msbuild() -> TestResult {
        let targets = "set(CMAKE_CONFIGURATION_TYPES Debug Release)\n\
                       set(CMAKE_CSharp_SOURCE_FILE_EXTENSIONS cs)\n\
                       add_library(app SHARED app.c $<$<CONFIG:Release>:app.cs>)\n";
        let debug = run_probe_config("C;CSharp", targets, 0, "Debug")?;
        assert!(debug.seen.is_empty(), "{:?}", debug.seen);
        assert!(
            !debug
                .commands
                .iter()
                .any(|command| command.contains("MSBuild"))
        );

        let release = run_probe_config("C;CSharp", targets, 0, "Release")?;
        assert_eq!(release.seen.len(), 1, "{:?}", release.seen);
        assert_eq!(release.seen[0].config, "Release");
        assert_eq!(release.commands, ["MSBuild.exe app.csproj /v:n"]);
        Ok(())
    }

    #[test]
    fn csharp_linker_language_selects_the_ide_backend() -> TestResult {
        let outcome = run_probe(
            "C;CSharp",
            "add_library(app SHARED app.c)\n\
             set_target_properties(app PROPERTIES LINKER_LANGUAGE CSharp)\n",
            0,
        )?;
        assert_eq!(outcome.seen.len(), 1, "{:?}", outcome.seen);
        Ok(())
    }
}
