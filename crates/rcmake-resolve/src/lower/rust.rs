//! Rust lowering rules of CMake 4.5.1 (experimental Rust support).
//!
//! CMake compiles each Rust source except the main crate root into an `.rlib`
//! "object". The link step compiles the main crate root and links each rlib as
//! a crate (`--extern=<name>=<rlib>`).

use rcmake_base::{BString, path_lex::Lexical, truth};
use rcmake_model::{ProjectModel, Target, TargetKind};

use super::shell::join_words;
use super::{definition, join, source_language};
use crate::sources::{SourcePaths, properties};

/// The `Rust_EMIT` value when the source property is unset or empty
/// (`cmSourceFile::GetRustEmitProperty`).
const DEFAULT_EMIT: &[u8] = b"link";

/// Return the `--edition=<Rust_EDITION>` flag of a target
/// (`cmGeneratorTarget::AddRustTargetFlags`).
pub(super) fn target_flags(target: &Target) -> Option<BString> {
    target
        .props
        .get(b"Rust_EDITION")
        .filter(|edition| !edition.is_empty())
        .map(|edition| [b"--edition=".as_slice(), edition].concat().into())
}

/// Return the `Rust_EMIT` value of a source (`cmSourceFile::GetRustEmitProperty`).
pub(super) fn emit(model: &ProjectModel, target: &Target, source: &[u8]) -> BString {
    properties(model.dir(target.dir), &source.into())
        .get(b"Rust_EMIT")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| DEFAULT_EMIT.into())
}

/// Return the object extension of a Rust source and whether its file name gets
/// the `lib` prefix. `cmGlobalGenerator::GetRustEmitOutputExtension` reads
/// `CMAKE_Rust_EMIT_<emit>_OUTPUT_EXTENSION`, and
/// `cmLocalGenerator::GetObjectFileNameWithoutTarget` prefixes a `link` output
/// with `lib` so rustc can use it as a crate.
pub(super) fn object_suffix<'a>(
    model: &'a ProjectModel,
    target: &Target,
    source: &[u8],
) -> (&'a [u8], bool) {
    let emit = emit(model, target, source);
    let suffix = definition(
        model,
        target.dir,
        &[b"CMAKE_Rust_EMIT_", emit.as_slice(), b"_OUTPUT_EXTENSION"].concat(),
    )
    .map_or(b"".as_slice(), |value| value.as_slice());
    (suffix, emit == DEFAULT_EMIT)
}

/// Add the `lib` prefix to the file name of an object path.
pub(super) fn with_lib_prefix(object: &[u8]) -> BString {
    let name_start = object
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(0, |slash| slash + 1);
    let (dir, name) = object.split_at(name_start);
    [dir, b"lib", name].concat().into()
}

/// Return the absolute path of the main crate root of a target, if it has one
/// (`cmGeneratorTarget::ComputeKindedSources`). An object library has none.
/// Otherwise `Rust_MAIN_CRATE_ROOT` names it, or the first Rust source is it.
///
/// With `paths`, a relative path resolves as a target source does, so a
/// generated crate root in the build tree resolves there.
pub(crate) fn main_crate_root<'s>(
    model: &ProjectModel,
    paths: Option<&SourcePaths<'_>>,
    target: &Target,
    sources: impl IntoIterator<Item = &'s BString>,
) -> Option<BString> {
    if target.kind == TargetKind::ObjectLibrary {
        return None;
    }
    let dir = model.dir(target.dir);
    let resolve = |source: &[u8]| {
        paths.and_then(|paths| paths.find(dir, source)).map_or_else(
            || Lexical::new(&join(&dir.source_dir, source)).normalize(),
            |found| Lexical::new(&found).normalize(),
        )
    };
    if let Some(root) = named_crate_root(target) {
        return Some(resolve(root));
    }
    sources
        .into_iter()
        .map(|source| (source, resolve(source)))
        .find(|(source, path)| is_rust_source(model, paths, target, source, path))
        .map(|(_, path)| path)
}

/// Return the non-empty `Rust_MAIN_CRATE_ROOT` property of a target.
pub(crate) fn named_crate_root(target: &Target) -> Option<&BString> {
    target
        .props
        .get(b"Rust_MAIN_CRATE_ROOT")
        .filter(|root| !root.is_empty())
}

/// Return whether a source compiles as Rust. `path` is the resolved absolute path
/// of `source`, the key of the source properties. A `HEADER_FILE_ONLY` source
/// does not compile.
fn is_rust_source(
    model: &ProjectModel,
    paths: Option<&SourcePaths<'_>>,
    target: &Target,
    source: &[u8],
    path: &BString,
) -> bool {
    let dir = model.dir(target.dir);
    let props = match paths {
        Some(paths) => paths.properties(dir, path),
        None => properties(dir, path),
    };
    let header_only = props
        .get(b"HEADER_FILE_ONLY")
        .is_some_and(|value| truth::is_on(value))
        || paths.is_some_and(|paths| paths.is_header_only(target.dir, path));
    if header_only {
        return false;
    }
    props
        .get(b"LANGUAGE")
        .filter(|language| !language.is_empty())
        .cloned()
        .or_else(|| source_language(model, target, source))
        .is_some_and(|language| language == b"Rust")
}

/// Split link objects into `<RUST_LINK_CRATES>` and `<RUST_NATIVE_OBJECTS>`
/// (`cmCommonTargetGenerator::ComputeRustFlagsForObjects`). An `.rlib` named
/// `lib<crate>.rs.rlib` gives `--extern=<crate>=<rlib>`. Any other object gives
/// `-Clink-arg=<object>`.
pub(super) fn link_arguments(
    objects: &[BString],
    quote: impl Fn(&[u8]) -> BString,
) -> (BString, BString) {
    let mut crates = Vec::new();
    let mut natives = Vec::new();
    for object in objects {
        let name = Lexical::new(object).filename();
        if let Some(stem) = name.strip_suffix(b".rlib") {
            // `lib<crate>.rs.rlib`, or `lib<hash>.rlib` with the short object names
            // of `CMAKE_OBJECT_PATH_MAX`.
            let crate_name = stem.strip_prefix(b"lib").unwrap_or(stem);
            let crate_name = crate_name.strip_suffix(b".rs").unwrap_or(crate_name);
            crates.push(BString::from(
                [b"--extern=", crate_name, b"=", &quote(object)].concat(),
            ));
        } else {
            natives.push(BString::from(
                [b"-Clink-arg=".as_slice(), &quote(object)].concat(),
            ));
        }
    }
    (join_words(crates), join_words(natives))
}

#[cfg(test)]
mod tests {
    use rcmake_base::BString;
    use rcmake_model::{BT, DirId, ProjectModel, Target, TargetKind, TargetOrigin};

    fn target(kind: TargetKind, sources: &[&str]) -> Target {
        let mut target = Target::new(
            "t".into(),
            kind,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target.sources = sources
            .iter()
            .map(|source| BT::new((*source).into(), Default::default()))
            .collect();
        target
    }

    fn model() -> ProjectModel {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        for (key, value) in [
            ("ENABLED_LANGUAGES", "C;Rust"),
            ("CMAKE_Rust_SOURCE_FILE_EXTENSIONS", "rs"),
            ("CMAKE_C_SOURCE_FILE_EXTENSIONS", "c"),
            ("CMAKE_Rust_EMIT_link_OUTPUT_EXTENSION", ".rlib"),
            ("CMAKE_Rust_EMIT_obj_OUTPUT_EXTENSION", ".o"),
        ] {
            model.global.props.set(key.into(), value.into());
        }
        model
    }

    #[test]
    fn edition_flag_comes_from_the_target_property() {
        let mut t = target(TargetKind::Executable, &[]);
        assert_eq!(super::target_flags(&t), None);
        t.props.set("Rust_EDITION".into(), "2021".into());
        assert_eq!(super::target_flags(&t), Some("--edition=2021".into()));
    }

    #[test]
    fn link_emit_gets_the_rlib_extension_and_the_lib_prefix() {
        let model = model();
        let t = target(TargetKind::ObjectLibrary, &[]);
        assert_eq!(
            super::object_suffix(&model, &t, b"a.rs"),
            (b".rlib".as_slice(), true)
        );
        assert_eq!(super::with_lib_prefix(b"dir/a.rs.rlib"), "dir/liba.rs.rlib");
        assert_eq!(super::with_lib_prefix(b"a.rs.rlib"), "liba.rs.rlib");
    }

    #[test]
    fn main_crate_root_is_the_first_rust_source_except_for_object_libraries() {
        let model = model();
        let sources: Vec<BString> = vec!["a.c".into(), "main.rs".into(), "b.rs".into()];
        let exe = target(TargetKind::Executable, &[]);
        assert_eq!(
            super::main_crate_root(&model, None, &exe, &sources),
            Some("/src/main.rs".into())
        );
        let mut named = exe.clone();
        named
            .props
            .set("Rust_MAIN_CRATE_ROOT".into(), "b.rs".into());
        assert_eq!(
            super::main_crate_root(&model, None, &named, &sources),
            Some("/src/b.rs".into())
        );
        let object = target(TargetKind::ObjectLibrary, &[]);
        assert_eq!(
            super::main_crate_root(&model, None, &object, &sources),
            None
        );
    }

    #[test]
    fn rlibs_become_extern_crates_and_other_objects_native_link_args() {
        let objects: Vec<BString> = vec![
            "CMakeFiles/e.dir/libedition_2015.rs.rlib".into(),
            "CMakeFiles/c.dir/native.c.o".into(),
        ];
        let (crates, natives) = super::link_arguments(&objects, |path| path.into());
        assert_eq!(
            crates,
            "--extern=edition_2015=CMakeFiles/e.dir/libedition_2015.rs.rlib"
        );
        assert_eq!(natives, "-Clink-arg=CMakeFiles/c.dir/native.c.o");
    }

    #[test]
    fn crate_names_drop_only_the_exact_lib_prefix_and_rs_suffix() {
        let objects: Vec<BString> = vec![
            "CMakeFiles/e.dir/libfoo.rs.rlib".into(),
            "CMakeFiles/e.dir/libabcd1234.rlib".into(),
            "CMakeFiles/e.dir/libfoo.rlib".into(),
        ];
        let (crates, _) = super::link_arguments(&objects, |path| path.into());
        assert_eq!(
            crates,
            "--extern=foo=CMakeFiles/e.dir/libfoo.rs.rlib \
             --extern=abcd1234=CMakeFiles/e.dir/libabcd1234.rlib \
             --extern=foo=CMakeFiles/e.dir/libfoo.rlib"
        );
    }
}
