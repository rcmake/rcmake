//! Write and build C# `try_compile` probe projects with the Visual Studio
//! generator and MSBuild, as CMake does.

use std::sync::Arc;

use rcmake_base::BString;
use rcmake_commands::{IdeProbeBackend, IdeProbeHook, IdeProbeRequest};
use rcmake_gen_common::ide::{BuildRequest, Jobs};
use rcmake_gen_vs::build::{RestoreMode, build_commands_with_restore};
use rcmake_host::{CommandSpec, path};
use rcmake_model::{Cache, GeneratorKind};

struct VsProbeBackend;

impl IdeProbeBackend for VsProbeBackend {
    /// `cmGlobalGenerator::TryCompile` builds verbosely with no parallel
    /// level and no package restore, so MSBuild gets `/v:n` and no `/m`
    /// or `/restore`.
    fn prepare(&self, request: &IdeProbeRequest<'_>) -> Result<Vec<CommandSpec>, String> {
        let Some(generator @ GeneratorKind::VisualStudio(version)) = request.model.generator else {
            return Err("A Visual Studio generator is required.".into());
        };
        rcmake_gen_vs::generate(
            version,
            request.result,
            request.model,
            request.host,
            request.directory,
        )
        .map_err(|error| error.to_string())?;
        let build_dir = path::from_native(request.directory);
        let targets: Vec<BString> = request.target.map(BString::from).into_iter().collect();
        let commands = build_commands_with_restore(
            &BuildRequest {
                generator,
                build_dir: &build_dir,
                project_name: request.project_name,
                make_program: request.make_program,
                config: Some(request.config),
                targets: &targets,
                jobs: Jobs::None,
                clean_first: false,
                verbose: true,
                native_args: &[],
                platform: request.platform,
            },
            RestoreMode::Off,
            &Cache::default(),
            request.host,
        )
        .map_err(|error| error.to_string())?;
        Ok(commands
            .into_iter()
            .filter_map(|command| {
                let (program, args) = command.argv.split_first()?;
                Some(CommandSpec {
                    program: program.clone(),
                    args: args.to_vec(),
                })
            })
            .collect())
    }
}

/// The session data that builds C# probes with MSBuild.
pub(super) fn hook() -> IdeProbeHook {
    IdeProbeHook(Arc::new(VsProbeBackend))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rcmake_base::BString;
    use rcmake_diag::Backtrace;
    use rcmake_genex::ConfigId;
    use rcmake_host::{Follow, Host, PureHost, path};
    use rcmake_model::{
        DirId, GeneratorKind, ProjectModel, Target, TargetKind, TargetOrigin, VsVersion,
    };
    use rcmake_resolve::ide::{IdeCompileSettings, IdeFacts, IdeSource, IdeSourceKind};
    use rcmake_resolve::{GenerationResult, ResolvedTarget, TargetMetadata};

    use rcmake_commands::IdeProbeRequest;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A C# probe target as the resolver gives it for `Debug`.
    fn csharp_probe(source: &Path, bin: &Path) -> Result<(ProjectModel, GenerationResult), String> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
        model.set_root_dirs(
            path::from_native_cmake(source),
            path::from_native_cmake(bin),
        );
        let root = model.dir_mut(DirId::ROOT);
        root.vars
            .insert("PROJECT_NAME".into(), "CMAKE_TRY_COMPILE".into());
        root.vars
            .insert("CMAKE_VS_PLATFORM_NAME".into(), "x64".into());
        root.vars
            .insert("CMAKE_SUPPRESS_REGENERATION".into(), "1".into());
        let target = Target::new(
            "cmTC_1".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            Default::default(),
        );
        let id = model
            .add_target(target)
            .map_err(|error| error.to_string())?;
        let mut ide = IdeFacts::default();
        ide.sources.push(IdeSource {
            skip_precompile_headers: false,
            path: path::from_native_cmake(&source.join("test.cs")),
            kind: IdeSourceKind::Compile {
                language: "CSharp".into(),
            },
            group: BString::default(),
            generated: false,
            excluded_configs: Vec::new(),
            file_set: None,
            package_location: None,
            compile: None,
        });
        ide.compile.push(IdeCompileSettings {
            language: "CSharp".into(),
            flags: Vec::new(),
            defines: Vec::new(),
            includes: Vec::new(),
        });
        let config = ConfigId("Debug".into());
        let result = GenerationResult {
            configs: vec![config.clone()],
            targets: vec![ResolvedTarget {
                rust_main_crate_root: None,
                fortran: None,
                id,
                config,
                metadata: TargetMetadata {
                    name: "cmTC_1".into(),
                    kind: TargetKind::Executable,
                    source_dir: Default::default(),
                    binary_dir: path::from_native(bin),
                    backtrace: Default::default(),
                    folder: None,
                    exclude_from_all: false,
                    generator_provided: false,
                },
                artifacts: Default::default(),
                compile_groups: Vec::new(),
                compile_units: Vec::new(),
                link: None,
                dependencies: Vec::new(),
                cxx_modules: None,
                ide: Some(Box::new(ide)),
            }],
            ..GenerationResult::default()
        };
        Ok((model, result))
    }

    #[test]
    fn csharp_probe_writes_a_csproj_and_builds_it_with_msbuild_as_cmake() -> TestResult {
        let top = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let (source, bin) = (top.join("src"), top.join("build"));
        let host = PureHost::new(bin.clone(), bin.join("cmake"));
        host.create_dir_all(&bin)?;
        let (model, result) = csharp_probe(&source, &bin)?;
        let commands = super::hook().0.prepare(&IdeProbeRequest {
            model: &model,
            result: &result,
            host: &host,
            directory: &bin,
            project_name: b"CMAKE_TRY_COMPILE",
            make_program: b"C:/VS/MSBuild.exe",
            platform: b"x64",
            config: b"Debug",
            target: Some(b"cmTC_1"),
        })?;
        let exists = |name: &str| host.metadata(&bin.join(name), Follow::Yes).is_ok();
        assert!(exists("CMAKE_TRY_COMPILE.sln"));
        assert!(exists("cmTC_1.csproj"));
        assert!(!exists("cmTC_1.vcxproj"));
        // `CMAKE_SUPPRESS_REGENERATION` removes the regeneration project.
        assert!(!exists("ZERO_CHECK.vcxproj"));
        let argv: Vec<Vec<BString>> = commands
            .iter()
            .map(|command| {
                std::iter::once(command.program.clone())
                    .chain(command.args.iter().cloned())
                    .collect()
            })
            .collect();
        // Verbose, no parallel level, and no package restore.
        assert_eq!(
            argv,
            [[
                "C:/VS/MSBuild.exe",
                "cmTC_1.csproj",
                "/p:Configuration=Debug",
                "/p:Platform=x64",
                "/p:VisualStudioVersion=17.0",
                "/v:n",
            ]
            .map(BString::from)]
        );
        Ok(())
    }
}
