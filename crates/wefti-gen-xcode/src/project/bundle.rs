//! Bundle metadata and files to embed in a product.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};

use wefti_base::path_lex::Lexical;
use wefti_gen_common::GenError;
use wefti_host::{ReadRange, path::to_native};
use wefti_model::{Target, TargetId};
use wefti_resolve::{
    ResolvedTarget,
    ide::{BundleKind, IdeFacts},
};

use crate::{
    object::{Isa, Reference, Value, attrs, list},
    phases,
    settings::{self, Product},
    text, workspace, write_file,
};

use super::{
    Project, TargetEntry, file_ref,
    sources::{BuildFiles, extension_file_type, references_config},
};

impl Project<'_> {
    pub(super) fn framework_headers(
        &mut self,
        raw: &Target,
        ide: &IdeFacts,
        files: &mut BuildFiles,
    ) {
        let source_dir = Lexical::new(&self.model.dir(raw.dir).source_dir);
        let mut visibility = BTreeMap::new();
        for (property, attribute) in [
            (b"PUBLIC_HEADER".as_slice(), "Public"),
            (b"PRIVATE_HEADER", "Private"),
        ] {
            if let Some(value) = ide.attributes.get(property) {
                for path in wefti_base::list::split(value, wefti_base::list::Empty::Drop) {
                    visibility.insert(
                        Lexical::new(&source_dir.append(&path)).normalize(),
                        attribute,
                    );
                }
            }
        }
        for source in &ide.sources {
            match source
                .package_location
                .as_ref()
                .map(|value| value.as_slice())
            {
                Some(b"Headers") => visibility.insert(source.path.clone(), "Public"),
                Some(b"PrivateHeaders") => visibility.insert(source.path.clone(), "Private"),
                _ => None,
            };
        }
        let headers = &mut files.headers;
        files.resources.retain(|file| {
            if self.set_header_visibility(file, &visibility) {
                headers.push(file.clone());
                false
            } else {
                true
            }
        });
        for file in &files.headers {
            self.set_header_visibility(file, &visibility);
        }
    }

    fn set_header_visibility(
        &mut self,
        file: &Reference,
        visibility: &BTreeMap<wefti_base::BString, &str>,
    ) -> bool {
        let key = (Isa::PBXBuildFile.name(), file.id.clone());
        let attribute = self
            .build_file_path(file)
            .and_then(|path| visibility.get(path.as_bytes()));
        if let Some(attribute) = attribute
            && let Some(build) = self.objects.entries.get_mut(&key)
        {
            build.attrs.insert(
                "settings".into(),
                Value::Dict(attrs([("ATTRIBUTES", list([*attribute]))])),
            );
            return true;
        }
        false
    }

    /// Return the source path of a file in a build phase.
    pub(super) fn build_file_path(&self, file: &Reference) -> Option<&str> {
        let entries = &self.objects.entries;
        let build = entries.get(&(Isa::PBXBuildFile.name(), file.id.clone()))?;
        let Value::Ref(file) = build.attrs.get("fileRef")? else {
            return None;
        };
        let file = entries.get(&(Isa::PBXFileReference.name(), file.id.clone()))?;
        match file.attrs.get("path")? {
            Value::Text(path) | Value::QuotedText(path) => Some(path),
            _ => None,
        }
    }

    pub(super) fn embeds(
        &mut self,
        key: &str,
        id: TargetId,
        raw: &Target,
        targets: &[TargetEntry<'_>],
        target_by_id: &HashMap<TargetId, usize>,
    ) -> Result<Vec<Reference>, GenError> {
        let mut phases = Vec::new();
        for (kind, destination, label) in [
            ("FRAMEWORKS", "10", "Embed Frameworks"),
            ("PLUGINS", "13", "Embed PlugIns"),
            ("APP_EXTENSIONS", "13", "Embed App Extensions"),
            ("XPC_SERVICES", "16", "Embed XPC Services"),
            ("RESOURCES", "7", "Embed Resources"),
        ] {
            let property = format!("XCODE_EMBED_{kind}");
            let Some(expression) = raw.props.get(property.as_bytes()) else {
                continue;
            };
            let property_value = |ide: &IdeFacts| ide.attributes.get(property.as_bytes()).cloned();
            let mut values = self.configs.iter().filter_map(|config| {
                let target = self.indices.resolved.get(&(id, config.as_bytes()))?;
                target.ide.as_deref().map(property_value)
            });
            let items = values.next().flatten().unwrap_or_default();
            if references_config(&text(expression))
                || values.any(|value| value.as_ref() != Some(&items))
            {
                return Err(GenError::Invalid(format!(
                    "Xcode does not support per-config {property}:\n  {expression}\nspecified for target:\n  {}", raw.name
                ).into()));
            }
            let key = format!("{key}/embed/{kind}");
            let mut files = Vec::new();
            let mut attributes = Vec::new();
            for (suffix, name) in [
                ("CODE_SIGN_ON_COPY", "CodeSignOnCopy"),
                ("REMOVE_HEADERS_ON_COPY", "RemoveHeadersOnCopy"),
            ] {
                if settings::on(raw, format!("{property}_{suffix}").as_bytes()) {
                    attributes.push(name);
                }
            }
            for (index, item) in settings::strings(&items).into_iter().enumerate() {
                let file_key = format!("{key}/{index}");
                let product = self
                    .model
                    .find_target(raw.dir, item.as_bytes())
                    .and_then(|id| target_by_id.get(&id).and_then(|&idx| targets.get(idx)))
                    .and_then(|target| target.product_ref.as_ref());
                let file = match product {
                    Some(product) => product.clone(),
                    None => file_ref(
                        &mut self.objects,
                        &file_key,
                        &item,
                        ("explicitFileType", extension_file_type(&item)),
                        "<absolute>",
                    )?,
                };
                files.push(phases::build_file(
                    &mut self.objects,
                    &format!("{file_key}/build"),
                    label,
                    &file,
                    attrs([("ATTRIBUTES", list(attributes.iter().copied()))]),
                )?);
            }
            if files.is_empty() {
                continue;
            }
            let path = raw
                .props
                .get(format!("{property}_PATH").as_bytes())
                .map_or_else(String::new, |p| text(p));
            phases.push(self.objects.add(
                Isa::PBXCopyFilesBuildPhase,
                &key,
                label,
                attrs([
                    ("buildActionMask", "2147483647".into()),
                    ("dstPath", path.into()),
                    ("dstSubfolderSpec", destination.into()),
                    ("files", list(files)),
                    ("name", label.into()),
                    ("runOnlyForDeploymentPostprocessing", "0".into()),
                ]),
            )?);
        }
        Ok(phases)
    }

    pub(super) fn info_plist(
        &self,
        raw: &Target,
        name: &str,
        product: &Product,
        facts: Option<&ResolvedTarget>,
    ) -> Result<Option<PathBuf>, GenError> {
        let (template, prefix, executable_key, package) = match product.bundle {
            BundleKind::None => return Ok(None),
            BundleKind::App { .. } => (
                "MacOSXBundleInfo.plist.in",
                "MACOSX_BUNDLE",
                "MACOSX_BUNDLE_EXECUTABLE_NAME",
                "APPL",
            ),
            BundleKind::Framework { .. } => (
                "MacOSXFrameworkInfo.plist.in",
                "MACOSX_FRAMEWORK",
                "MACOSX_FRAMEWORK_NAME",
                "FMWK",
            ),
            BundleKind::Bundle { .. } => (
                "MacOSXBundleInfo.plist.in",
                "MACOSX_BUNDLE",
                "MACOSX_BUNDLE_EXECUTABLE_NAME",
                "BNDL",
            ),
        };
        if let Some(plist) = facts
            .and_then(|facts| facts.ide.as_ref())
            .and_then(|ide| ide.info_plist.as_ref())
        {
            let path = self.bin.join(text(plist));
            if self.host.metadata(&path, wefti_host::Follow::Yes).is_ok() {
                return Ok(Some(path));
            }
        }
        let custom = raw.props.get(format!("{prefix}_INFO_PLIST").as_bytes());
        let template_path = custom
            .map(|path| to_native(&self.model.dir(raw.dir).source_dir).join(text(path)))
            .or_else(|| {
                self.model
                    .definition(raw.dir, b"CMAKE_ROOT")
                    .map(|root| to_native(root).join("Modules").join(template))
            });
        let input = match template_path {
            Some(path) => self
                .host
                .read(&path, ReadRange::All { limit: 1024 * 1024 })
                .map(|data| text(&data))
                .map_err(|error| {
                    GenError::Invalid(format!("Cannot read {}: {error}", path.display()).into())
                })?,
            None => format!(
                "{}{}<dict><key>CFBundleExecutable</key><string>${{{executable_key}}}</string>\n<key>CFBundleIdentifier</key><string>$(PRODUCT_BUNDLE_IDENTIFIER)</string>\n<key>CFBundlePackageType</key><string>{package}</string>\n<key>CFBundleVersion</key><string>1</string></dict>\n</plist>\n",
                workspace::XML,
                workspace::PLIST
            ),
        };
        let lookup = |key: &str| {
            if key == executable_key {
                return "$(EXECUTABLE_NAME)".into();
            }
            raw.props
                .get(key.as_bytes())
                .or_else(|| self.model.definition(raw.dir, key.as_bytes()))
                .map_or_else(String::new, |value| text(value))
        };
        let info = expand_plist(&input, lookup);
        let path = to_native(&self.model.dir(raw.dir).binary_dir)
            .join(format!("CMakeFiles/{name}.dir/Info.plist"));
        let path = self.bin.join(path);
        write_file(self.host, &path, &info)?;
        Ok(Some(path))
    }
}

fn expand_plist(mut input: &str, lookup: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    while let Some((start, open)) = input.match_indices(['@', '$']).next() {
        let Some(tail) = input.get(start + open.len()..) else {
            break;
        };
        out.push_str(input.get(..start).unwrap_or_default());
        let token = if open == "@" {
            tail.split_once('@')
        } else {
            tail.strip_prefix('{').and_then(|tail| tail.split_once('}'))
        };
        if let Some((key, rest)) = token.filter(|(key, _)| {
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }) {
            out.push_str(&lookup(key));
            input = rest;
        } else {
            out.push_str(open);
            input = tail;
        }
    }
    out.push_str(input);
    out
}
