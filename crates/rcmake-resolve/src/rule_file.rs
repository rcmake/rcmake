//! The `.rule` file that carries a custom command without a main dependency.

use rcmake_base::{BString, ByteSlice, hash::HashAlgo, path_lex::Lexical};
use rcmake_model::{DirId, GeneratorKind, ProjectModel};

/// Return the `.rule` file of the custom command whose first output is
/// `abs_output` (an absolute path, after `ComputeCustomCommandRuleFileName`).
///
/// - A Visual Studio generator uses [`visual_studio_rule_file`] with the top
///   build directory (`cmGlobalVisualStudio10Generator::GenerateRuleFile`).
/// - Another generator appends `.rule`. When the `CMAKE_CFG_INTDIR` value of
///   the generator starts with `$`, each occurrence of that value becomes
///   `/CMakeFiles` (`cmGlobalGenerator::GenerateRuleFile`). The value does not
///   depend on the directory that enables a language.
#[must_use]
pub fn generator_rule_file(model: &ProjectModel, abs_output: &[u8]) -> BString {
    // A model without a generator (such as a File API reply of a saved
    // build tree) names it in the `CMAKE_GENERATOR` cache entry.
    let generator = model.generator.or_else(|| {
        model
            .cache
            .get(b"CMAKE_GENERATOR")
            .and_then(|entry| GeneratorKind::from_name(&entry.value))
    });
    if let Some(GeneratorKind::VisualStudio(_)) = generator {
        return visual_studio_rule_file(&model.dir(DirId::ROOT).binary_dir, abs_output);
    }
    let mut rule = BString::from(abs_output);
    rule.extend_from_slice(b".rule");
    match generator
        .map(GeneratorKind::cfg_int_dir)
        .filter(|dir| dir.starts_with('$'))
    {
        Some(config_dir) => rule.replace(config_dir, b"/CMakeFiles").into(),
        None => rule,
    }
}

/// `cmGlobalVisualStudio10Generator::GenerateRuleFile`: the `.rule` file of
/// `output` is `<top>/CMakeFiles/<md5>/<file name>.rule`, where `<md5>` is the
/// MD5 hash of the directory of `output` (without a trailing slash).
#[must_use]
pub fn visual_studio_rule_file(top: &[u8], output: &[u8]) -> BString {
    let path = Lexical::new(output);
    let digest = HashAlgo::Md5.hex_digest(path.parent());
    let mut rule = BString::from(top);
    for part in [
        b"/CMakeFiles/".as_slice(),
        digest.as_bytes(),
        b"/",
        path.filename(),
        b".rule",
    ] {
        rule.extend_from_slice(part);
    }
    rule
}

#[cfg(test)]
mod tests {
    use rcmake_model::{GeneratorKind, ProjectModel, VsVersion};

    use super::{generator_rule_file, visual_studio_rule_file};

    #[test]
    fn rule_file_follows_the_generator() {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
        // MD5 of `/build/sub`.
        let digest = rcmake_base::hash::HashAlgo::Md5.hex_digest(b"/build/sub");
        let expected = format!("/build/CMakeFiles/{digest}/gen.h.rule");
        assert_eq!(generator_rule_file(&model, b"/build/sub/gen.h"), expected);
        assert_eq!(
            visual_studio_rule_file(b"/build", b"/build/sub/gen.h"),
            expected
        );

        // No directory defines `CMAKE_CFG_INTDIR`, as when only a
        // subdirectory enables a language.
        model.generator = Some(GeneratorKind::Xcode);
        assert_eq!(
            generator_rule_file(
                &model,
                b"/build/$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME)/gen.h"
            ),
            "/build//CMakeFiles/gen.h.rule"
        );

        model.generator = Some(GeneratorKind::Ninja);
        assert_eq!(
            generator_rule_file(&model, b"/build/sub/gen.h"),
            "/build/sub/gen.h.rule"
        );
    }
}
