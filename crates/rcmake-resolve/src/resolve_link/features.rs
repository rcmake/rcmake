use std::collections::HashMap;

use rcmake_base::{BString, ByteSlice, list, shell::quote, truth};
use rcmake_model::{ProjectModel, Target};

use super::{LinkFragment, LinkFragmentRole, ResolvedLinkItem, ResolvedLinkKind, link_fragment};
use crate::{ResolveError, lower, sources::SourcePaths, usage::link_options::Wrapper};

#[derive(Clone)]
struct Definition {
    prefix: BString,
    suffix: BString,
    template: Option<BString>,
}

/// The feature placeholders of a library that the link line names as
/// `-l<name>` because it has no SONAME (`cmComputeLinkInformation::AddUserItem`).
pub(super) struct NamedItem {
    /// `<LIBRARY>`: the library name and the link library suffix, such as `bar`.
    pub(super) library: BString,
    /// `<LIB_ITEM>`: the file name of the library, such as `libbar.so`.
    pub(super) lib_item: BString,
    /// `<LINK_ITEM>`: the option that links the library, such as `-lbar`.
    pub(super) link_item: BString,
}

pub(super) struct Features<'a, 'host> {
    model: &'a ProjectModel,
    target: &'a Target,
    paths: &'a SourcePaths<'host>,
    language: &'a BString,
    wrapper: Wrapper<'a>,
    definitions: HashMap<(bool, BString), Definition>,
}

impl<'a, 'host> Features<'a, 'host> {
    pub(super) fn new(
        model: &'a ProjectModel,
        target: &'a Target,
        paths: &'a SourcePaths<'host>,
        language: &'a BString,
    ) -> Self {
        Self {
            model,
            target,
            paths,
            language,
            wrapper: Wrapper::new(model, target, language, b"LINKER"),
            definitions: HashMap::new(),
        }
    }

    pub(super) fn append<'item>(
        &mut self,
        items: impl IntoIterator<Item = &'item ResolvedLinkItem>,
        fragments: &mut Vec<LinkFragment>,
        plain: &mut impl FnMut(&ResolvedLinkItem, &mut Vec<LinkFragment>) -> Option<NamedItem>,
    ) -> Result<(), ResolveError> {
        let mut library = None::<(&ResolvedLinkItem, Definition)>;
        for item in items {
            let feature = item
                .feature
                .as_ref()
                .filter(|name| name.as_slice() != b"DEFAULT");
            if library
                .as_ref()
                .is_some_and(|(first, _)| first.feature.as_ref() != feature)
                && let Some((first, definition)) = library.take()
            {
                self.push(fragments, &definition.suffix, first)?;
            }
            if let ResolvedLinkKind::Group { feature, members } = &item.kind {
                let definition = self.definition(true, feature)?;
                self.push(fragments, &definition.prefix, item)?;
                self.append(members.iter(), fragments, plain)?;
                self.push(fragments, &definition.suffix, item)?;
                continue;
            }
            if let Some(feature) = feature
                && library.is_none()
            {
                let definition = self.definition(false, feature)?;
                self.push(fragments, &definition.prefix, item)?;
                library = Some((item, definition));
            }
            let start = fragments.len();
            let named = plain(item, fragments);
            if let Some((first, definition)) = library.as_ref()
                && let Some(template) = definition.template.as_ref()
            {
                if let Some(named) = &named {
                    // `AddUserItem` decorates the name without a backtrace.
                    for fragment in fragments
                        .iter_mut()
                        .skip(start)
                        .filter(|fragment| fragment.role == LinkFragmentRole::Libraries)
                    {
                        fragment.text.value = self.expand_named(template, named)?;
                    }
                    continue;
                }
                let is_framework_feature = first.feature.as_deref().is_some_and(|name| {
                    matches!(
                        name.as_slice(),
                        b"FRAMEWORK"
                            | b"WEAK_FRAMEWORK"
                            | b"NEEDED_FRAMEWORK"
                            | b"REEXPORT_FRAMEWORK"
                            | b"LAZY_FRAMEWORK"
                    )
                });
                for fragment in fragments
                    .iter_mut()
                    .skip(start)
                    .filter(|fragment| fragment.role == LinkFragmentRole::Libraries)
                {
                    let value = &fragment.text.value;
                    // A feature names a framework by its bundle name.
                    let framework = value
                        .strip_prefix(b"-framework ")
                        .map(|name| name.strip_suffix(b".framework").unwrap_or(name))
                        .or_else(|| match item.kind {
                            ResolvedLinkKind::Library(_) => {
                                crate::lower::framework_bundle_name(value)
                            }
                            ResolvedLinkKind::Raw if !value.contains(&b'/') => item
                                .text
                                .value
                                .strip_suffix(b".framework")
                                .filter(|name| !name.is_empty()),
                            _ => None,
                        });
                    let use_path = framework.is_none()
                        && (value.contains(&b'/')
                            || matches!(item.kind, ResolvedLinkKind::Library(_)));
                    let raw = item.text.value.as_slice();
                    if !use_path
                        && (raw.starts_with(b"-")
                            || raw.starts_with(b"$")
                            || raw.starts_with(b"`")
                            || raw.starts_with(b"LINKER:"))
                    {
                        continue;
                    }
                    let template = alternative(template, use_path);
                    let comma_arguments = template
                        .strip_prefix(b"LINKER:")
                        .is_some_and(|arguments| !arguments.starts_with(b"SHELL:"));
                    let definition = |key: &[u8]| {
                        lower::definition(self.model, self.target.dir, key)
                            .map_or(b"".as_slice(), |v| v.as_slice())
                    };
                    let suffix = definition(b"CMAKE_LINK_LIBRARY_SUFFIX");
                    let name = [library_name(raw, &definition), suffix].concat();
                    let flag =
                        lower::definition(self.model, self.target.dir, b"CMAKE_LINK_LIBRARY_FLAG")
                            .map_or(b"-l".as_slice(), |v| v.as_slice());
                    let expand = |template: &[u8]| {
                        let word = |arg: &[u8]| {
                            if comma_arguments {
                                BString::from(arg)
                            } else {
                                quote(arg)
                            }
                        };
                        let fragment_word = |arg: &[u8]| {
                            if comma_arguments {
                                unquote_link_word(arg)
                            } else {
                                BString::from(arg)
                            }
                        };
                        lower::expand_rule(template, |key| match key {
                            b"LINK_ITEM" | b"LIBRARY" | b"LIB_ITEM" if use_path => {
                                Some(fragment_word(value))
                            }
                            b"LIBRARY" | b"LIB_ITEM" if framework.is_some() => {
                                framework.map(fragment_word)
                            }
                            b"LINK_ITEM" if framework.is_some() => framework.map(|name| {
                                [b"-framework ", fragment_word(name).as_slice()]
                                    .concat()
                                    .into()
                            }),
                            b"LINK_ITEM" => Some(word(&[flag, &name].concat())),
                            b"LIBRARY" => Some(word(&name)),
                            b"LIB_ITEM" => Some(word(raw)),
                            _ => None,
                        })
                    };
                    let rendered = if comma_arguments {
                        // Let the wrapper split commas before it sees library paths.
                        let args = self.wrapper.expand(&template)?;
                        render_arguments(args.iter().map(|arg| expand(arg)))
                    } else {
                        self.render(&expand(&template))?
                    };
                    fragment.text.value = rendered;
                    if is_framework_feature {
                        // Match `cmComputeLinkInformation::AddFrameworkItem` and
                        // `AddTargetItem`: built-in Apple framework link features carry
                        // no backtrace, while other features (such as `WHOLE_ARCHIVE` or
                        // custom features wrapping a framework) preserve it.
                        fragment.text.backtrace = Default::default();
                    }
                }
            }
        }
        if let Some((item, definition)) = library {
            self.push(fragments, &definition.suffix, item)?;
        }
        Ok(())
    }

    /// Return the link line text of `named` with the `$<LINK_LIBRARY:...>`
    /// feature `feature`.
    pub(super) fn decorate_named(
        &mut self,
        feature: &BString,
        named: &NamedItem,
    ) -> Result<BString, ResolveError> {
        match self.definition(false, feature)?.template {
            Some(template) => self.expand_named(&template, named),
            None => Ok(quote(&named.link_item)),
        }
    }

    /// Expand the `NAME{...}` form of `template` for `named`
    /// (`FeatureDescriptor::GetDecoratedItem` with `ItemIsPath::No`).
    fn expand_named(&self, template: &[u8], named: &NamedItem) -> Result<BString, ResolveError> {
        let template = alternative(template, false);
        let comma_arguments = template
            .strip_prefix(b"LINKER:")
            .is_some_and(|arguments| !arguments.starts_with(b"SHELL:"));
        let expand = |template: &[u8]| {
            let word = |arg: &[u8]| {
                if comma_arguments {
                    BString::from(arg)
                } else {
                    quote(arg)
                }
            };
            lower::expand_rule(template, |key| match key {
                b"LIBRARY" => Some(word(&named.library)),
                b"LIB_ITEM" => Some(word(&named.lib_item)),
                b"LINK_ITEM" => Some(word(&named.link_item)),
                _ => None,
            })
        };
        if comma_arguments {
            let args = self.wrapper.expand(&template)?;
            Ok(render_arguments(args.iter().map(|arg| expand(arg))))
        } else {
            self.render(&expand(&template))
        }
    }

    fn render(&self, text: &BString) -> Result<BString, ResolveError> {
        if !text.starts_with(b"LINKER:") {
            return Ok(text.clone());
        }
        Ok(render_arguments(self.wrapper.expand(text)?))
    }

    fn push(
        &self,
        fragments: &mut Vec<LinkFragment>,
        text: &BString,
        item: &ResolvedLinkItem,
    ) -> Result<(), ResolveError> {
        if !text.is_empty() {
            fragments.push(link_fragment(
                self.render(text)?,
                &item.text,
                LinkFragmentRole::Libraries,
            ));
        }
        Ok(())
    }

    pub(super) fn visual_studio_whole_archive(&self) -> Option<BString> {
        let definition = self.definitions.get(&(false, "WHOLE_ARCHIVE".into()))?;
        let template = alternative(definition.template.as_ref()?, true);
        (!template.is_empty()).then(|| template.into())
    }

    fn definition(&mut self, group: bool, feature: &BString) -> Result<Definition, ResolveError> {
        let key = (group, feature.clone());
        if let Some(definition) = self.definitions.get(&key) {
            return Ok(definition.clone());
        }
        let operator = if group { "LINK_GROUP" } else { "LINK_LIBRARY" };
        let specific = format!("CMAKE_{}_{operator}_USING_{feature}", self.language);
        let generic = format!("CMAKE_{operator}_USING_{feature}");
        let find = |key: &str| lower::definition(self.model, self.target.dir, key.as_bytes());
        let supports = |key: &str| find(&format!("{key}_SUPPORTED"));
        let target = &self.target.name;
        let language = self.language;
        let describe = |reason| {
            self.error(format!(
                "Feature '{feature}', specified through generator-expression '$<{operator}>' to link target '{target}', is not {reason} for the '{language}' link language."
            ))
        };
        let variable = if supports(&specific).is_some() {
            &specific
        } else {
            &generic
        };
        if !supports(variable).is_some_and(|value| truth::is_on(value)) {
            return Err(describe("supported"));
        }
        let value = find(variable).ok_or_else(|| describe("defined"))?;
        // CMake keeps empty elements here, so an empty value is one empty element.
        let mut elements = if value.is_empty() {
            vec![BString::default()]
        } else {
            list::split(value, list::Empty::Keep)
        }
        .into_iter();
        let malformed = |reason| {
            self.error(format!(
            "Feature '{feature}', specified by variable '{variable}', is malformed ({reason}) and cannot be used to link target '{target}'."
        ))
        };
        let definition = match (group, elements.len()) {
            (true, 2) => Definition {
                prefix: elements.next().unwrap_or_default(),
                suffix: elements.next().unwrap_or_default(),
                template: None,
            },
            (false, 1 | 3) => {
                let prefix = if elements.len() == 3 {
                    elements.next().unwrap_or_default()
                } else {
                    BString::default()
                };
                let template = elements.next().unwrap_or_default();
                validate_template(&template).map_err(malformed)?;
                Definition {
                    prefix,
                    suffix: elements.next().unwrap_or_default(),
                    template: Some(template),
                }
            }
            _ => return Err(malformed("wrong number of elements")),
        };
        self.definitions.insert(key, definition.clone());
        Ok(definition)
    }

    fn error(&self, body: String) -> ResolveError {
        self.paths
            .target_error(self.model, self.target, body.into())
    }
}

fn render_arguments(args: impl IntoIterator<Item = BString>) -> BString {
    let parts: Vec<_> = args.into_iter().map(|arg| quote(&arg)).collect();
    parts
        .iter()
        .map(|arg| arg.as_slice())
        .collect::<Vec<_>>()
        .join(b" ".as_slice())
        .into()
}

fn unquote_link_word(arg: &[u8]) -> BString {
    arg.strip_prefix(b"'")
        .and_then(|word| word.strip_suffix(b"'"))
        .map_or_else(|| arg.into(), |word| word.replace(b"'\\''", b"'").into())
}

fn validate_template(value: &[u8]) -> Result<(), &'static str> {
    let has_placeholder = |template: &[u8]| {
        [b"<LIBRARY>".as_slice(), b"<LIB_ITEM>", b"<LINK_ITEM>"]
            .iter()
            .any(|placeholder| {
                template
                    .windows(placeholder.len())
                    .any(|token| token == *placeholder)
            })
    };
    if !has_placeholder(&alternative(value, true)) {
        return Err(if value.windows(5).any(|token| token == b"PATH{") {
            "\"<LIBRARY>\", \"<LIB_ITEM>\", or \"<LINK_ITEM>\" patterns are missing for \"PATH{}\" alternative"
        } else {
            "\"<LIBRARY>\", \"<LIB_ITEM>\", or \"<LINK_ITEM>\" patterns are missing"
        });
    }
    if !has_placeholder(&alternative(value, false)) {
        return Err(
            "\"<LIBRARY>\", \"<LIB_ITEM>\", or \"<LINK_ITEM>\" patterns are missing for \"NAME{}\" alternative",
        );
    }
    Ok(())
}

fn alternative(template: &[u8], use_path: bool) -> Vec<u8> {
    let (active, inactive) = if use_path {
        (b"PATH{", b"NAME{")
    } else {
        (b"NAME{", b"PATH{")
    };
    let position = |value: &[u8], tag: &[u8]| value.windows(tag.len()).position(|part| part == tag);
    let mut value = template.to_vec();
    if let Some(start) = position(&value, inactive)
        && let Some(tail) = value.get(start + inactive.len()..)
        && let Some(end) = position(tail, b"}")
    {
        value.drain(start..start + inactive.len() + end + 1);
    }
    if let Some(start) = position(&value, active) {
        value.drain(start..start + active.len());
        if let Some(end) = value.get(start..).and_then(|tail| position(tail, b"}")) {
            value.remove(start + end);
        }
    }
    value
}

fn library_name<'a, 'model>(
    raw: &'a [u8],
    definition: &impl Fn(&[u8]) -> &'model [u8],
) -> &'a [u8] {
    for (prefix, suffix) in [
        (
            b"CMAKE_IMPORT_LIBRARY_PREFIX".as_slice(),
            b"CMAKE_IMPORT_LIBRARY_SUFFIX".as_slice(),
        ),
        (
            b"CMAKE_SHARED_LIBRARY_PREFIX",
            b"CMAKE_SHARED_LIBRARY_SUFFIX",
        ),
        (
            b"CMAKE_STATIC_LIBRARY_PREFIX",
            b"CMAKE_STATIC_LIBRARY_SUFFIX",
        ),
    ] {
        let extension = definition(suffix);
        if !extension.is_empty()
            && let Some(name) = raw
                .strip_prefix(definition(prefix))
                .and_then(|name| name.strip_suffix(extension))
        {
            return name;
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use rcmake_base::BString;
    use rcmake_diag::{Backtrace, Frame, FrameKind};
    use rcmake_host::PureHost;
    use rcmake_model::{BT, DirId, ProjectModel, Target, TargetKind, TargetOrigin, UsageScope};

    use super::*;

    fn sample_bt(line: u32) -> Backtrace {
        Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line,
            name: Some(b"target_link_libraries".as_slice().into()),
            kind: FrameKind::Command,
        })
    }

    #[test]
    fn framework_feature_omits_backtrace_while_regular_library_feature_keeps_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let root = model.dir_mut(DirId::ROOT);
        root.vars.insert(
            "CMAKE_LINK_LIBRARY_USING_FRAMEWORK_SUPPORTED".into(),
            "TRUE".into(),
        );
        root.vars.insert(
            "CMAKE_LINK_LIBRARY_USING_FRAMEWORK".into(),
            "-framework <LIBRARY>".into(),
        );
        root.vars.insert(
            "CMAKE_LINK_LIBRARY_USING_CUSTOM_SUPPORTED".into(),
            "TRUE".into(),
        );
        root.vars.insert(
            "CMAKE_LINK_LIBRARY_USING_CUSTOM".into(),
            "-l<LIBRARY>".into(),
        );

        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            Default::default(),
        );
        let host = PureHost::default();
        let paths = SourcePaths::new(&host);
        let lang = BString::from("CXX");
        let mut features = Features::new(&model, &target, &paths, &lang);

        let fw_item = ResolvedLinkItem {
            kind: ResolvedLinkKind::Raw,
            text: BT::new("CoreFoundation.framework".into(), sample_bt(10)),
            feature: Some("FRAMEWORK".into()),
            direct: true,
            scope: UsageScope::Private,
            injected_by: None,
        };
        let lib_item = ResolvedLinkItem {
            kind: ResolvedLinkKind::Raw,
            text: BT::new("m".into(), sample_bt(11)),
            feature: Some("CUSTOM".into()),
            direct: true,
            scope: UsageScope::Private,
            injected_by: None,
        };
        let mut fragments = Vec::new();
        features.append([&fw_item, &lib_item], &mut fragments, &mut |item, out| {
            out.push(link_fragment(
                item.text.value.clone(),
                &item.text,
                LinkFragmentRole::Libraries,
            ));
            None
        })?;
        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].text.value, "-framework CoreFoundation");
        assert!(
            fragments[0].text.backtrace.top().is_none(),
            "framework feature fragment must omit backtrace"
        );
        assert_eq!(fragments[1].text.value, "-lm");
        assert!(
            fragments[1].text.backtrace.top().is_some(),
            "non-framework library feature fragment must keep backtrace"
        );
        Ok(())
    }
}
