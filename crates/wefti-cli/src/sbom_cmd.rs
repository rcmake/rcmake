// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti sbom` command and configured project inputs.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wefti_api::{FIND_TRACE_MAX_BYTES, FIND_TRACE_PATH, FindTraceDocument};
use wefti_base::{BString, parse_source_date_epoch};
use wefti_buildinfo::{CacheRecord, parse_cache};
use wefti_eval::find_trace::FindOutcome;
use wefti_fetch::{LEGACY_LOCK_FILE_NAME, LOCK_FILE_NAME, LockEntry, LockFile, atomic_write};
use wefti_gen_common::sbom::{
    cyclonedx::render_cyclonedx,
    project::{Compiler, FetchDependency, FoundPackage, ProjectInventory, render_spdx},
};
use wefti_host::{FileKind, Follow, Host, Stream, path};
use wefti_json::{ParseBudget, ReadOptions, ToJson, Value, parse_bounded};
use wefti_store::Digest;

const USAGE: &str = "Usage: wefti sbom [<dir>] [--format spdx|cyclonedx] [--output <file>] [--source <src_dir>] [-h|--help]\n";
const CACHE_NAME: &str = "CMakeCache.txt";
const CACHE_LIMIT: u64 = 16 << 20;
const LOCK_LIMIT: u64 = 4 << 20;
const DIGEST_PATH: &str = "CMakeFiles/wefti/drift-digests-v1.json";
const DIGEST_LIMIT: u64 = 32 << 10;
pub(crate) const JSON_OPTIONS: ReadOptions = ReadOptions {
    allow_comments: false,
    dup_keys_last_wins: false,
};

#[derive(Clone, Copy, Default)]
enum Format {
    #[default]
    Spdx,
    CycloneDx,
}

#[derive(Default)]
struct Options {
    tree: TreeOptions,
    output: Option<BString>,
    format: Format,
}

#[derive(Default)]
pub(crate) struct TreeOptions {
    pub(crate) build: Option<BString>,
    pub(crate) source: Option<BString>,
}

pub(crate) fn option_value<'a>(
    args: &mut impl Iterator<Item = &'a BString>,
    error: &'static str,
) -> Result<&'a BString, &'static str> {
    args.next()
        .filter(|value| !value.is_empty() && !value.starts_with(b"-"))
        .ok_or(error)
}

impl Options {
    fn parse(args: &[BString]) -> Result<Option<Self>, &'static str> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_slice() {
                b"-h" | b"--help" => return Ok(None),
                b"--source" => {
                    options.tree.source = Some(
                        option_value(&mut args, "Specify a source directory after --source.")?
                            .clone(),
                    );
                }
                b"--output" => {
                    options.output =
                        Some(option_value(&mut args, "Specify a file after --output.")?.clone());
                }
                b"--format" => {
                    options.format =
                        match option_value(&mut args, "Specify a format after --format.")?
                            .as_slice()
                        {
                            b"spdx" | b"spdx-3.0.1" => Format::Spdx,
                            b"cyclonedx" | b"cyclonedx-1.6" | b"cdx" => Format::CycloneDx,
                            _ => return Err("Use spdx or cyclonedx for --format."),
                        };
                }
                arg if !arg.starts_with(b"-")
                    && !arg.is_empty()
                    && options.tree.build.is_none() =>
                {
                    options.tree.build = Some(arg.into());
                }
                _ => return Err("Specify one build directory and use the options shown below."),
            }
        }
        Ok(Some(options))
    }
}

pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let options = match Options::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            host.write_out(Stream::Stdout, USAGE.as_bytes());
            return 0;
        }
        Err(error) => {
            host.write_out(
                Stream::Stderr,
                format!("wefti sbom: {error}\n{USAGE}").as_bytes(),
            );
            return 2;
        }
    };
    match generate(host.as_ref(), &options) {
        Ok(()) => 0,
        Err(error) => {
            host.write_out(Stream::Stderr, format!("wefti sbom: {error}\n").as_bytes());
            1
        }
    }
}

fn generate(host: &dyn Host, options: &Options) -> Result<(), String> {
    let tree = ProjectTree::load(host, &options.tree)?;
    let cache_path = tree.build.join(CACHE_NAME);
    let name = tree.value(b"CMAKE_PROJECT_NAME").ok_or_else(|| {
        format!(
            "{} has no project name. Configure the project before generating an SBOM.",
            cache_path.display()
        )
    })?;
    let epoch = host
        .env_get(b"SOURCE_DATE_EPOCH")
        .map(|value| {
            parse_source_date_epoch(&value)
                .ok_or("Specify SOURCE_DATE_EPOCH as signed decimal seconds.")
        })
        .transpose()?;
    let mut lock = LockFile::default();
    for path in tree.lock_paths() {
        if let Some(file) = load_lock(host, &path)? {
            lock = file;
            break;
        }
    }
    let inventory = ProjectInventory {
        name: name.to_string(),
        version: tree
            .value(b"CMAKE_PROJECT_VERSION")
            .map(ToString::to_string),
        source_dir: path::from_native(&tree.source).to_string(),
        build_dir: path::from_native(&tree.build).to_string(),
        generator: tree.value(b"CMAKE_GENERATOR").map(ToString::to_string),
        dependencies: fetch_dependencies(&lock),
        packages: tree.packages(host)?,
        compilers: tree.compilers(host)?,
        source_date_epoch: epoch,
    };
    let bytes = match options.format {
        Format::Spdx => render_spdx(&inventory),
        Format::CycloneDx => render_cyclonedx(&inventory),
    }
    .map_err(|error| error.to_string())?;
    if let Some(output) = &options.output {
        write_output(host, output, &bytes)?;
    } else {
        host.write_out(Stream::Stdout, &bytes);
    }
    Ok(())
}

fn write_output(host: &dyn Host, output: &[u8], bytes: &[u8]) -> Result<(), String> {
    let destination = host.initial_cwd().join(path::to_native(output));
    let mut ancestors: Vec<_> = destination.ancestors().collect();
    while let Some(part) = ancestors.pop() {
        let target = ancestors.is_empty();
        let expected = if target {
            FileKind::File
        } else {
            FileKind::Dir
        };
        match host.metadata_fresh(part, Follow::No) {
            Ok(meta) if meta.kind == expected => {}
            Ok(meta) if meta.kind == FileKind::Symlink => {
                return Err(format!(
                    "Output path contains a symbolic link at {}.",
                    part.display()
                ));
            }
            Ok(_) => return Err(format!("Invalid output path component {}.", part.display())),
            Err(error) if target && error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot inspect {}. {error}", part.display())),
        }
    }
    atomic_write(host, &destination, bytes).map_err(|error| error.to_string())
}

pub(crate) fn read_optional(
    host: &dyn Host,
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    match host.read_regular(path, limit) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Cannot read {}. {error}", path.display())),
    }
}

pub(crate) fn load_lock(host: &dyn Host, path: &Path) -> Result<Option<LockFile>, String> {
    read_optional(host, path, LOCK_LIMIT)?
        .map(|bytes| {
            LockFile::parse(&bytes).map_err(|error| format!("{}: {error}", path.display()))
        })
        .transpose()
}

pub(crate) fn lock_names(lock: &LockFile) -> BTreeSet<String> {
    let json = ToJson::to_json(lock);
    json.get("entries")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(BTreeMap::keys)
        .map(ToString::to_string)
        .chain(lock.declared.keys().cloned())
        .collect()
}

fn fetch_dependencies(lock: &LockFile) -> Vec<FetchDependency> {
    lock_names(lock)
        .into_iter()
        .map(|name| {
            let declared = lock.declared.get(&name);
            let mut dependency = FetchDependency {
                name: name.clone(),
                ..FetchDependency::default()
            };
            if let Some(declared) = declared {
                dependency.name.clone_from(&declared.name);
                dependency.spec = Some(declared.spec.clone());
                dependency.tag.clone_from(&declared.tag);
                dependency.commit_sha.clone_from(&declared.pinned_commit);
                dependency.sha256.clone_from(&declared.sha256);
                dependency.link_target.clone_from(&declared.link_target);
                if declared.sha256.is_some() && declared.spec.starts_with("https://") {
                    dependency.url = Some(declared.spec.clone());
                }
            }
            match lock.get(&name) {
                Some(LockEntry::Git(entry)) => {
                    dependency.url = Some(entry.repository.clone());
                    dependency.commit_sha = Some(entry.commit.to_ascii_lowercase());
                    dependency.tag = dependency.tag.or_else(|| entry.tag.clone());
                }
                Some(LockEntry::Url(entry)) => {
                    dependency.url = entry.urls.first().cloned();
                    dependency.sha256 = Some(entry.sha256.to_hex());
                    dependency.size = Some(entry.size);
                }
                None => {}
            }
            let source = dependency.url.as_deref().or(dependency.spec.as_deref());
            dependency.purl =
                source.and_then(|source| github_purl(source, dependency.commit_sha.as_deref()));
            dependency
        })
        .collect()
}

fn github_purl(source: &str, commit: Option<&str>) -> Option<String> {
    let repository = [
        "https://github.com/",
        "http://github.com/",
        "ssh://github.com/",
        "github.com:",
        "gh:",
    ]
    .into_iter()
    .find_map(|prefix| source.strip_prefix(prefix))?;
    let (owner, rest) = repository.split_once('/')?;
    let repo = rest.split(['/', '@']).next()?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if ![owner, repo].into_iter().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    }) {
        return None;
    }
    let mut purl = format!(
        "pkg:github/{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    );
    if let Some(commit) = commit {
        purl.push('@');
        purl.push_str(commit);
    }
    Some(purl)
}

pub(crate) struct ProjectTree {
    pub(crate) build: PathBuf,
    pub(crate) source: PathBuf,
    cache: BTreeMap<BString, CacheRecord>,
}

impl ProjectTree {
    pub(crate) fn load(host: &dyn Host, options: &TreeOptions) -> Result<Self, String> {
        let cwd = host.initial_cwd();
        let build = options.build.as_ref().map_or_else(
            || {
                let default = cwd.join("build");
                if host
                    .metadata(&default.join(CACHE_NAME), Follow::Yes)
                    .is_ok_and(|meta| meta.kind == FileKind::File)
                {
                    default
                } else {
                    cwd.clone()
                }
            },
            |value| super::resolve_cli_path(host, value),
        );
        let cache = read_optional(host, &build.join(CACHE_NAME), CACHE_LIMIT)?
            .map_or_else(BTreeMap::new, |bytes| parse_cache(&bytes));
        let source = options
            .source
            .as_ref()
            .or_else(|| {
                cache
                    .get(b"CMAKE_HOME_DIRECTORY".as_slice())
                    .map(|entry| &entry.value)
            })
            .filter(|value| !value.is_empty())
            .map_or(cwd, |value| super::resolve_cli_path(host, value));
        Ok(Self {
            build,
            source,
            cache,
        })
    }

    pub(crate) fn lock_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [LOCK_FILE_NAME, LEGACY_LOCK_FILE_NAME]
            .into_iter()
            .map(|name| self.source.join(name))
    }

    fn value(&self, key: &[u8]) -> Option<&BString> {
        self.cache
            .get(key)
            .map(|entry| &entry.value)
            .filter(|value| !value.is_empty())
    }

    pub(crate) fn packages(&self, host: &dyn Host) -> Result<Vec<FoundPackage>, String> {
        let trace_path = self.build.join(FIND_TRACE_PATH);
        let Some(bytes) = read_optional(host, &trace_path, FIND_TRACE_MAX_BYTES as u64)? else {
            return Ok(Vec::new());
        };
        let document = FindTraceDocument::parse(&bytes)
            .ok_or_else(|| format!("Invalid find package trace in {}.", trace_path.display()))?;
        Ok(document
            .store
            .calls
            .into_iter()
            .map(|call| {
                let selected = call.selected.as_ref();
                FoundPackage {
                    name: call.name.to_string(),
                    version: call
                        .version
                        .as_ref()
                        .or_else(|| selected.and_then(|item| item.version.as_ref()))
                        .map(ToString::to_string),
                    config_file: selected.map(|item| item.file.to_string()),
                    mode: selected
                        .map(|item| item.mode)
                        .or(call.request.mode)
                        .map(|mode| mode.label().into()),
                    found: call.outcome == FindOutcome::Found,
                }
            })
            .collect())
    }

    fn compilers(&self, host: &dyn Host) -> Result<Vec<Compiler>, String> {
        let receipt = optional_json(host, &self.build.join(crate::drift::RECEIPT), 1 << 20)?;
        let languages = receipt
            .as_ref()
            .and_then(|value| value.get("languages"))
            .and_then(Value::as_object);
        let digest_file = optional_json(host, &self.build.join(DIGEST_PATH), DIGEST_LIMIT)?;
        let digests: BTreeMap<&str, Digest> = digest_file
            .as_ref()
            .and_then(|value| value.get("files"))
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(|file| {
                Some((
                    file.get("path")?.as_str()?,
                    Digest::from_hex(file.get("sha256")?.as_str()?)?,
                ))
            })
            .collect();
        Ok(self
            .cache
            .iter()
            .filter_map(|(key, entry)| {
                let language = std::str::from_utf8(key)
                    .ok()?
                    .strip_prefix("CMAKE_")?
                    .strip_suffix("_COMPILER")?;
                if language.is_empty()
                    || !language
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || entry.value.is_empty()
                    || entry.value.ends_with(b"-NOTFOUND")
                {
                    return None;
                }
                let compiler_path = entry.value.to_string();
                let saved = languages.and_then(|values| values.get(language.as_bytes()));
                let tool = saved
                    .and_then(|value| value.get("compiler"))
                    .filter(|tool| {
                        tool.get("supplied").and_then(Value::as_str) == Some(&compiler_path)
                    });
                let resolved = tool
                    .and_then(|value| value.get("resolved"))
                    .and_then(Value::as_str)
                    .map(|value| path::to_native(value.as_bytes()))
                    .or_else(|| {
                        host.canonicalize(&self.build.join(path::to_native(&entry.value)))
                            .ok()
                    });
                let digest = digests
                    .get(compiler_path.as_str())
                    .copied()
                    .or_else(|| {
                        let resolved = path::from_native(resolved.as_deref()?);
                        digests.get(std::str::from_utf8(&resolved).ok()?).copied()
                    })
                    .or_else(|| Digest::from_hex(tool?.get("sha256")?.as_str()?));
                let field = |suffix: &str, receipt_key: &str| {
                    self.value(format!("CMAKE_{language}_COMPILER_{suffix}").as_bytes())
                        .map(ToString::to_string)
                        .or_else(|| {
                            tool.and(saved)?
                                .get(receipt_key)?
                                .as_str()
                                .filter(|value| !value.is_empty())
                                .map(str::to_owned)
                        })
                };
                Some(Compiler {
                    language: language.to_owned(),
                    id: field("ID", "id"),
                    version: field("VERSION", "version"),
                    path: compiler_path,
                    digest: digest.map(Digest::to_hex),
                })
            })
            .collect())
    }
}

fn optional_json(host: &dyn Host, path: &Path, limit: u64) -> Result<Option<Value>, String> {
    read_optional(host, path, limit)?
        .map(|bytes| {
            parse_bounded(
                &bytes,
                &JSON_OPTIONS,
                &ParseBudget::artifact(limit as usize),
            )
            .map_err(|error| format!("Invalid JSON in {}. {error}", path.display()))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn formats_and_paths_are_parsed() {
        for (argument, cyclonedx) in [
            ("spdx", false),
            ("spdx-3.0.1", false),
            ("cyclonedx", true),
            ("cyclonedx-1.6", true),
            ("cdx", true),
        ] {
            let args = [
                "obj",
                "--format",
                argument,
                "--output",
                "bill.json",
                "--source",
                "src",
            ]
            .map(BString::from);
            let options = Options::parse(&args)
                .expect("valid options")
                .expect("not help");
            assert_eq!(matches!(options.format, Format::CycloneDx), cyclonedx);
            assert_eq!(options.tree.build, Some("obj".into()));
            assert_eq!(options.tree.source, Some("src".into()));
            assert_eq!(options.output, Some("bill.json".into()));
        }
        assert!(Options::parse(&["--format".into(), "bad".into()]).is_err());
        assert!(Options::parse(&["--output".into(), "--source".into()]).is_err());
    }

    #[test]
    fn tree_detects_build_cache_and_honors_explicit_source() {
        let host = PureHost::default();
        let cwd = host.initial_cwd();
        let source = cwd.join("src");
        let build = cwd.join("build");
        host.seed_file(
            &build.join(CACHE_NAME),
            format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", source.display()).as_bytes(),
        )
        .expect("seed cache");
        let root = ProjectTree::load(&host, &TreeOptions::default()).expect("tree");
        assert_eq!(root.build, build);
        assert_eq!(root.source, source);
        let explicit = TreeOptions {
            source: Some("other".into()),
            ..TreeOptions::default()
        };
        let tree = ProjectTree::load(&host, &explicit).expect("tree");
        assert_eq!(tree.source, cwd.join("other"));
    }

    #[test]
    fn github_identity_uses_canonical_names_and_pinned_revisions() {
        assert_eq!(
            github_purl("https://github.com/Example/Library.git", Some("0123")).as_deref(),
            Some("pkg:github/example/library@0123")
        );
        assert_eq!(
            github_purl("https://github.com/Example/Library/archive/v1.tar.gz", None).as_deref(),
            Some("pkg:github/example/library")
        );
        assert!(github_purl("https://github.com.invalid/Example/Library", None).is_none());
        assert!(github_purl("https://github.com//Library", None).is_none());
    }
}
