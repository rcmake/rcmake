//! Generate the NMake scan for compiler depfiles.

use super::*;

pub(super) fn captures_msvc_includes(step: &Step<'_>) -> bool {
    step.depfile.is_some()
        && matches!(step.action, BuildStep::Compile { invocation, .. }
            if invocation.shell().find(b" -E cmake_cl_compile_depends ").is_some())
}

pub(super) struct TargetDepend {
    pub(super) scan_goal: BString,
    info: BString,
    makefile: BString,
    internal: BString,
    source_root: Option<BString>,
}

impl TargetDepend {
    pub(super) fn new(target: &Target<'_>, model: Option<&ProjectModel>) -> Self {
        let dir = Lexical::new(Lexical::new(&target.file).parent());
        Self {
            scan_goal: dir.append(b"compiler_depend"),
            info: dir.append(b"CompilerDependInfo.cmake"),
            makefile: dir.append(b"compiler_depend.make"),
            internal: dir.append(b"compiler_depend.internal"),
            source_root: model.map(|model| model.dir(DirId::ROOT).source_dir.clone()),
        }
    }

    pub(super) fn clean_products(&self) -> [&BString; 2] {
        [&self.makefile, &self.internal]
    }

    pub(super) fn write(
        &self,
        host: &dyn Host,
        build_dir: &Path,
        target: &Target<'_>,
    ) -> Result<(), GenError> {
        let mut out = b"set(CMAKE_DEPENDS_DEPENDENCY_FILES\n".to_vec();
        for step in target
            .rules
            .iter()
            .filter(|step| captures_msvc_includes(step))
        {
            if let (BuildStep::Compile { source, .. }, Some(depfile)) = (step.action, &step.depfile)
            {
                for value in [source.as_slice(), &step.goal, b"msvc", depfile] {
                    out.extend_from_slice(b"  ");
                    fortran::cmake_argument(&mut out, value, true);
                    out.push(b'\n');
                }
            }
        }
        out.extend_from_slice(b")\n");
        write_makefile(host, build_dir, &self.info, &out)
    }

    pub(super) fn emit(&self, out: &mut Vec<u8>, build_dir: &Path) -> Result<(), GenError> {
        let build = path::from_native_cmake(build_dir);
        let source = self.source_root.as_ref().unwrap_or(&build);
        recipe::include_nmake_file(out, &self.makefile)?;
        fortran::emit_depend(
            MakeDialect::NMake,
            out,
            &fortran::DependencyRule {
                source_dir: source,
                target_source_dir: source,
                build_dir: &build,
                target_build_dir: &build,
                depend_info: &self.info,
                goal: &self.scan_goal,
            },
            &[],
        )
    }
}
