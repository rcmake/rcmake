use wefti_base::{BString, ByteSlice, list, path_lex::Lexical, shell::quote, truth};
use wefti_genex::ConfigId;
use wefti_model::{DirId, GeneratorKind, ProjectModel, Target};

use super::Variant;
use crate::ResolveError;
use crate::lower::{definition, is_darwin, target_property};

pub(in crate::lower) fn architectures(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> Vec<BString> {
    if !is_darwin(model, target.dir) {
        return Vec::new();
    }
    let key = [&b"OSX_ARCHITECTURES_"[..], &config.0.to_ascii_uppercase()].concat();
    let mut architectures = (!config.0.is_empty())
        .then(|| target.props.get(&key))
        .flatten()
        .or_else(|| target_property(model, target, b"OSX_ARCHITECTURES"))
        .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop));
    if architectures.is_empty()
        && matches!(
            language,
            b"C" | b"CXX" | b"OBJC" | b"OBJCXX" | b"ASM" | b"SYCL" | b"Swift"
        )
        && compiler_target(model, target, language).is_none()
        && let Some(default) = definition(model, target.dir, b"_CMAKE_APPLE_ARCHS_DEFAULT")
    {
        architectures = list::split(default, list::Empty::Drop);
    }
    architectures
}

fn compiler_target<'a>(
    model: &'a ProjectModel,
    target: &Target,
    language: &[u8],
) -> Option<&'a BString> {
    definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_COMPILER_TARGET"].concat(),
    )
    .filter(|value| !value.is_empty())
}

pub(in crate::lower) fn flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    filter_arch: Option<&[u8]>,
) -> Result<Vec<BString>, ResolveError> {
    if !is_darwin(model, target.dir) {
        return Ok(Vec::new());
    }
    let architectures = architectures(model, target, config, language);
    let selected = |arch: &BString| filter_arch.is_none_or(|selected| arch == selected);
    let mut flags = Vec::new();
    if matches!(
        language,
        b"C" | b"CXX" | b"OBJC" | b"OBJCXX" | b"ASM" | b"SYCL"
    ) {
        for arch in architectures.iter().filter(|arch| selected(arch)) {
            flags.push("-arch".into());
            flags.push(quote(arch));
        }
    }
    let sysroot = definition(model, target.dir, b"CMAKE_OSX_SYSROOT")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            definition(
                model,
                target.dir,
                &[b"CMAKE_", language, b"_COMPILER_APPLE_SYSROOT_REQUIRED"].concat(),
            )
            .filter(|value| truth::is_on(value))
            .and_then(|_| definition(model, target.dir, b"_CMAKE_OSX_SYSROOT_PATH"))
        });
    let sysroot_flag = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_SYSROOT_FLAG"].concat(),
    )
    .map_or(b"-isysroot".as_slice(), |value| value.as_slice());
    let sysroot = sysroot.filter(|value| !value.is_empty() && value.as_slice() != b"/");
    if language == b"Swift"
        && model.generator == Some(GeneratorKind::Xcode)
        && compiler_target(model, target, language).is_none()
        && let Some(triple) = xcode_swift_target(
            model,
            target.dir,
            filter_arch.or_else(|| architectures.first().map(|arch| arch.as_slice())),
            sysroot.map(|sdk| sdk.as_slice()),
        )
    {
        flags.extend(["-target".into(), quote(&triple)]);
    }
    let map = sdk_map(model, target.dir)?;
    if !sysroot_flag.is_empty() {
        let per_arch = architectures
            .iter()
            .filter_map(|arch| {
                let sdk = map
                    .get(arch)
                    .filter(|sdk| !truth::is_off(sdk) && sdk.as_slice() != b"/")?;
                Some((arch, sdk))
            })
            .collect::<Vec<_>>();
        if per_arch.iter().any(|(_, sdk)| Some(*sdk) != sysroot) {
            for (arch, sdk) in per_arch.into_iter().filter(|(arch, _)| selected(arch)) {
                flags.push(quote(&[b"-Xarch_", arch.as_slice()].concat()));
                flags.push(quote(&[sysroot_flag, sdk.as_slice()].concat()));
            }
        } else if let Some(sdk) = sysroot {
            flags.push(sysroot_flag.into());
            flags.push(quote(sdk));
        }
    }
    if let Some(version) = definition(model, target.dir, b"CMAKE_OSX_DEPLOYMENT_TARGET")
        .filter(|value| !value.is_empty())
        && let Some(template) = definition(
            model,
            target.dir,
            &[b"CMAKE_", language, b"_OSX_DEPLOYMENT_TARGET_FLAG"].concat(),
        )
        .filter(|value| !value.is_empty())
        && (!version.starts_with(b"--target=")
            || compiler_target(model, target, language).is_none())
    {
        let arch = architectures
            .iter()
            .find(|arch| arch.as_slice() == b"arm64")
            .or_else(|| architectures.first())
            .map_or(b"arm64".as_slice(), |arch| arch.as_slice());
        let mut flag = template.replacen(b"<ARCH>", arch, 1);
        if flag.find(b"<VERSION_MIN>").is_some() {
            flag = flag.replacen(b"<VERSION_MIN>", version, 1);
        } else {
            flag.extend_from_slice(version);
        }
        flags.push(crate::lower::shell::raw_flags(model, target.dir, &flag));
    }
    Ok(flags)
}

fn xcode_swift_target(
    model: &ProjectModel,
    dir: DirId,
    arch: Option<&[u8]>,
    sysroot: Option<&[u8]>,
) -> Option<BString> {
    let sdk = sysroot
        .map(|path| Lexical::new(path).filename().to_ascii_lowercase())
        .unwrap_or_default();
    let system = if sdk.starts_with(b"iphone") {
        b"iOS"
    } else if sdk.starts_with(b"appletv") {
        b"tvOS"
    } else if sdk.starts_with(b"watch") {
        b"watchOS"
    } else if sdk.starts_with(b"xr") {
        b"visionOS"
    } else {
        super::system(model, dir)
    };
    let variant = super::variant(model, dir);
    let version = definition(model, dir, b"CMAKE_OSX_DEPLOYMENT_TARGET")
        .filter(|value| !value.is_empty())
        .map(|value| value.as_slice());
    let platform: &[u8] = match system {
        b"iOS" => b"ios",
        b"tvOS" => b"tvos",
        b"watchOS" => b"watchos",
        b"visionOS" => b"xros",
        b"Darwin" if version.is_some() => b"macosx",
        _ => return None,
    };
    let suffix: &[u8] = match variant {
        Some(Variant::Simulator) => b"-simulator",
        Some(Variant::Catalyst) => b"-macabi",
        None => b"",
    };
    let arch = arch.unwrap_or_else(|| match (system, variant) {
        (b"watchOS", None) => b"arm64_32",
        (b"Darwin", _) | (_, Some(Variant::Simulator | Variant::Catalyst)) => {
            match definition(model, dir, b"CMAKE_HOST_SYSTEM_PROCESSOR")
                .map(|value| value.as_slice())
            {
                Some(b"x86_64") => b"x86_64",
                Some(b"arm64" | b"aarch64") => b"arm64",
                _ if cfg!(target_arch = "x86_64") => b"x86_64",
                _ => b"arm64",
            }
        }
        _ => b"arm64",
    });
    let version = version.unwrap_or_else(|| {
        if variant != Some(Variant::Catalyst)
            && let Some(stem) = sdk.strip_suffix(b".sdk")
            && let Some(start) = stem.iter().position(u8::is_ascii_digit)
        {
            stem.get(start..).unwrap_or_default()
        } else {
            b""
        }
    });
    Some(
        [arch, b"-apple-", platform, version, suffix]
            .concat()
            .into(),
    )
}

pub(crate) fn sdk_map(
    model: &ProjectModel,
    dir: DirId,
) -> Result<std::collections::BTreeMap<BString, BString>, ResolveError> {
    let Some(value) = definition(model, dir, b"CMAKE_APPLE_ARCH_SYSROOTS") else {
        return Ok(Default::default());
    };
    let archs = definition(model, dir, b"CMAKE_OSX_ARCHITECTURES")
        .map_or(b"".as_slice(), |value| value.as_slice());
    let keys = list::split(archs, list::Empty::Drop);
    let values = list::split(value, list::Empty::Keep);
    if keys.len() != values.len() {
        let archs = BString::from(archs);
        return Err(ResolveError::Message(
            format!("CMAKE_APPLE_ARCH_SYSROOTS:\n  {value}\nis not the same length as CMAKE_OSX_ARCHITECTURES:\n  {archs}").into(),
        ));
    }
    Ok(keys.into_iter().zip(values).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_model::{TargetKind, TargetOrigin};

    #[test]
    fn swift_sdk_target_defaults_apply_only_to_xcode() -> Result<(), ResolveError> {
        let mut model = ProjectModel::default();
        let mut target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let config = ConfigId::default();
        let vars = &mut model.dir_mut(DirId::ROOT).vars;
        vars.insert("CMAKE_SYSTEM_NAME".into(), "iOS".into());
        vars.insert("CMAKE_Swift_SYSROOT_FLAG".into(), "-sdk".into());
        let sdk = "/SDKs/iPhoneSimulator18.0.sdk";
        vars.insert("CMAKE_OSX_SYSROOT".into(), sdk.into());
        target.props.set("OSX_ARCHITECTURES".into(), "arm64".into());

        for (generator, expected) in [
            (GeneratorKind::Xcode, Some("arm64-apple-ios18.0-simulator")),
            (GeneratorKind::Ninja, None),
            (GeneratorKind::UnixMakefiles, None),
        ] {
            model.generator = Some(generator);
            let mut args = Vec::new();
            if let Some(triple) = expected {
                args.extend(["-target", triple]);
            }
            args.extend(["-sdk", sdk]);
            assert_eq!(flags(&model, &target, &config, b"Swift", None)?, args);
        }

        model.generator = Some(GeneratorKind::Xcode);
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("CMAKE_OSX_DEPLOYMENT_TARGET".into(), "17.0".into());
        assert_eq!(
            flags(&model, &target, &config, b"Swift", Some(b"x86_64"))?,
            ["-target", "x86_64-apple-ios17.0-simulator", "-sdk", sdk]
        );
        model.dir_mut(DirId::ROOT).vars.insert(
            "CMAKE_Swift_COMPILER_TARGET".into(),
            "arm64-apple-ios17.0-simulator".into(),
        );
        assert_eq!(
            flags(&model, &target, &config, b"Swift", None)?,
            ["-sdk", sdk]
        );
        Ok(())
    }

    #[test]
    fn deployment_flags_follow_the_language_definition() -> Result<(), ResolveError> {
        let mut model = ProjectModel::default();
        let mut target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let config = ConfigId::default();
        let vision = "--target=<ARCH>-apple-xros<VERSION_MIN>-simulator";
        for (system, version, archs, template, expected) in [
            (
                "Darwin",
                "14.0",
                "",
                Some("-mmacosx-version-min="),
                Some("-mmacosx-version-min=14.0"),
            ),
            (
                "iOS",
                "18.0",
                "arm64",
                Some("-miphoneos-version-min="),
                Some("-miphoneos-version-min=18.0"),
            ),
            (
                "iOS",
                "18.0",
                "arm64",
                Some("-mios-simulator-version-min="),
                Some("-mios-simulator-version-min=18.0"),
            ),
            ("iOS", "18.0", "", Some(""), None),
            ("iOS", "18.0", "", None, None),
            (
                "iOS",
                "18.0",
                "",
                Some("-custom=<VERSION_MIN>-sdk"),
                Some("-custom=18.0-sdk"),
            ),
            (
                "visionOS",
                "2.0",
                "",
                Some(vision),
                Some("--target=arm64-apple-xros2.0-simulator"),
            ),
            (
                "visionOS",
                "2.0",
                "x86_64;arm64",
                Some(vision),
                Some("--target=arm64-apple-xros2.0-simulator"),
            ),
            (
                "visionOS",
                "2.0",
                "x86_64",
                Some(vision),
                Some("--target=x86_64-apple-xros2.0-simulator"),
            ),
        ] {
            let vars = &mut model.dir_mut(DirId::ROOT).vars;
            vars.insert("CMAKE_SYSTEM_NAME".into(), system.into());
            vars.insert("CMAKE_OSX_DEPLOYMENT_TARGET".into(), version.into());
            vars.remove(b"CMAKE_C_OSX_DEPLOYMENT_TARGET_FLAG".as_slice());
            if let Some(template) = template {
                vars.insert("CMAKE_C_OSX_DEPLOYMENT_TARGET_FLAG".into(), template.into());
            }
            target.props.set("OSX_ARCHITECTURES".into(), archs.into());
            let mut expected_flags = Vec::new();
            for arch in archs.split(';').filter(|arch| !arch.is_empty()) {
                expected_flags.extend([BString::from("-arch"), BString::from(arch)]);
            }
            expected_flags.extend(expected.map(BString::from));
            assert_eq!(flags(&model, &target, &config, b"C", None)?, expected_flags);
        }
        Ok(())
    }
}
