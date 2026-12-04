use std::collections::BTreeSet;

use indexmap::IndexMap;
use wefti_base::{BString, list, truth::is_on};
use wefti_genex::{EvalContext, EvalSite, TargetHandle};
use wefti_model::{ProjectModel, Target, UsageField};
use wefti_resolve::{ResolvedTarget, usage::UsageResolver};

use super::super::{Bool, Object, Value, members, strings};
use crate::{GenError, genex};

pub(super) fn interface_includes(
    model: &ProjectModel,
    usage: &mut UsageResolver<'_>,
    resolved: &ResolvedTarget,
    target: &Target,
) -> Result<Vec<Value>, GenError> {
    let property = |field: UsageField| {
        target
            .usage
            .fields
            .get(&field)
            .map(|entries| list::join(entries.iter().map(|entry| &entry.value)))
            .or_else(|| target.props.get(field.name().as_bytes()).cloned())
    };
    let Some(includes) = property(UsageField::InterfaceIncludeDirectories) else {
        return Ok(Vec::new());
    };
    let system_includes = property(UsageField::InterfaceSystemIncludeDirectories);
    let all_system = target
        .props
        .get(b"SYSTEM")
        .map_or(target.is_imported(), |value| is_on(value))
        && !(target.is_imported()
            && target
                .props
                .get(b"IMPORTED_NO_SYSTEM")
                .is_some_and(|value| is_on(value)));
    let mut languages = model
        .global
        .props
        .get(b"ENABLED_LANGUAGES")
        .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop));
    languages.retain(|language| language != "NONE");
    languages.sort_unstable();
    languages.dedup();
    let handle = TargetHandle(resolved.id.index() as u32);
    let mut context = EvalContext {
        head: Some(handle),
        current: Some(handle),
        config: resolved.config.clone(),
        site: EvalSite {
            property: Some("INCLUDE_DIRECTORIES".into()),
            backtrace: target.backtrace.clone(),
        },
        ..Default::default()
    };
    let mut paths = IndexMap::<(BString, bool), Vec<BString>>::new();
    for language in languages
        .iter()
        .map(Some)
        .chain(languages.is_empty().then_some(None))
    {
        context.language = language.cloned();
        let mut evaluate = |value: &[u8]| {
            genex(usage, target.dir, &context, value, None).map(|value| {
                list::split(&value, list::Empty::Drop)
                    .into_iter()
                    .map(|path| normalize_include_separators(&path))
            })
        };
        let system = system_includes
            .as_deref()
            .map(|value| evaluate(value))
            .transpose()?
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>();
        for path in evaluate(&includes)? {
            let system = all_system || system.contains(&path);
            let entry = paths.entry((path, system)).or_default();
            if let Some(language) = language
                && entry.last() != Some(language)
            {
                entry.push(language.clone());
            }
        }
    }
    Ok(paths
        .into_iter()
        .map(|((path, system), supported)| {
            let mut entry = members([("path", Value::string(path))]);
            if system {
                entry.insert("isSystem".into(), Bool(true));
            }
            if supported.len() != languages.len() {
                entry.insert("languages".into(), strings(&supported));
            }
            Object(entry)
        })
        .collect())
}

pub(super) fn normalize_include_separators(path: &[u8]) -> BString {
    let separator = |byte: u8| if byte == b'\\' { b'/' } else { byte };
    let mut path: Vec<_> = path.iter().copied().map(separator).collect();
    let unc = matches!(path.as_slice(), [b'/', b'/', ..]) && path.get(2) != Some(&b'/');
    path.dedup_by(|a, b| *a == b'/' && *b == b'/');
    // Keep two leading slashes for UNC paths.
    if unc {
        path.insert(0, b'/');
    }
    if matches!(path.as_slice(), [.., previous, b'/'] if *previous != b'/')
        && !matches!(path.as_slice(), [_, b':', b'/'])
    {
        path.pop();
    }
    path.into()
}

#[cfg(test)]
mod tests {
    use wefti_diag::{Backtrace, PolicyMap};
    use wefti_genex::ConfigId;
    use wefti_host::PureHost;
    use wefti_model::{BT, DirId, ProjectModel, Target, TargetKind, TargetOrigin, UsageField};
    use wefti_resolve::usage::UsageResolver;

    use super::*;

    #[test]
    fn preserves_build_local_interface_and_drops_install_interface()
    -> Result<(), Box<dyn std::error::Error>> {
        let entries = include_entries(
            "$<BUILD_INTERFACE:/src/build_inc>;$<BUILD_LOCAL_INTERFACE:/src/local_inc>;$<INSTALL_INTERFACE:include>",
            "",
        )?;
        assert_eq!(
            entries,
            ["/src/build_inc", "/src/local_inc"]
                .map(|path| Object(members([("path", Value::string(path))])))
        );
        Ok(())
    }

    #[test]
    fn normalizes_interface_includes_before_grouping() -> Result<(), Box<dyn std::error::Error>> {
        let entries = include_entries(
            r"/;/src/dir/..//./y///;/src/dir/.././y/;//server//share//;C://;///x//y/;\dir\inc;//;$<$<COMPILE_LANGUAGE:C>:/d//>;$<$<COMPILE_LANGUAGE:CXX>:/d/>",
            "/src/dir/.././y/;$<$<COMPILE_LANGUAGE:C>:/d/>",
        )?;
        let path = |path| Object(members([("path", Value::string(path))]));
        let language = |language| strings(&[BString::from(language)]);
        assert_eq!(
            entries,
            [
                path("/"),
                Object(members([
                    ("path", Value::string("/src/dir/.././y")),
                    ("isSystem", Bool(true))
                ])),
                path("//server/share"),
                path("C:/"),
                path("/x/y"),
                path("/dir/inc"),
                path("//"),
                Object(members([
                    ("path", Value::string("/d")),
                    ("isSystem", Bool(true)),
                    ("languages", language("C"))
                ])),
                Object(members([
                    ("path", Value::string("/d")),
                    ("languages", language("CXX"))
                ])),
            ]
        );
        Ok(())
    }

    fn include_entries(
        includes: &str,
        system: &str,
    ) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        model
            .global
            .props
            .set("ENABLED_LANGUAGES".into(), "C;CXX".into());
        let mut target = Target::new(
            "iface".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        target.usage.push(
            UsageField::InterfaceIncludeDirectories,
            BT::new(includes.into(), Backtrace::default()),
        );
        target.usage.push(
            UsageField::InterfaceSystemIncludeDirectories,
            BT::new(system.into(), Backtrace::default()),
        );
        let id = model.add_target(target)?;
        let host = PureHost::default();
        let resolved_all = wefti_resolve::resolve(&model, &host, &[ConfigId::default()])?;
        let resolved = resolved_all
            .targets
            .iter()
            .find(|t| t.id == id)
            .ok_or("missing resolved target")?;
        let raw = model.target(id).ok_or("missing target")?;
        let mut usage = UsageResolver::new(&model);
        Ok(interface_includes(&model, &mut usage, resolved, raw)?)
    }
}
