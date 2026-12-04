// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Duration;

use wefti_base::BString;
use wefti_fetch::{DeclaredEntry, GitEntry, LockEntry, UrlEntry};
use wefti_host::{CommandSpec, Host, Input, Output, ProcessResult, RunRequest};

use super::{
    registry,
    spec::{Add, validate_identifier},
};

const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

pub(super) enum Source {
    Git { repository: String },
    Archive,
    Find,
}

pub(super) struct Dependency {
    pub(super) entry: DeclaredEntry,
    pub(super) source: Source,
}

impl Dependency {
    pub(super) fn new(args: Add) -> Result<Self, String> {
        let Add {
            source: spec,
            find,
            name,
            link,
            visibility,
            components,
            sha256,
            tag,
            commit,
        } = args;
        let (name, spec, link, source, tag) = if find {
            (
                spec.clone(),
                format!("find:{spec}"),
                link,
                Source::Find,
                None,
            )
        } else if let Some(github) = spec.strip_prefix("gh:") {
            let (path, inline_ref) = github
                .split_once('@')
                .map_or((github, None), |(path, tag)| (path, Some(tag)));
            if let Some(value) = inline_ref {
                validate_ref(value)?;
            }
            let (owner, repo) = path.split_once('/').ok_or("Use gh:owner/repo[@ref].")?;
            if !valid_github_part(owner) || !valid_github_part(repo) {
                return Err("Invalid GitHub repository. Use gh:owner/repo[@ref].".into());
            }
            let repo = repo.strip_suffix(".git").unwrap_or(repo);
            if !valid_github_part(repo) {
                return Err("Invalid GitHub repository name.".into());
            }
            let repository = format!("https://github.com/{owner}/{repo}.git");
            let name = name.unwrap_or_else(|| repo.to_owned());
            (
                name,
                spec.clone(),
                link,
                Source::Git { repository },
                tag.or_else(|| inline_ref.map(str::to_owned)),
            )
        } else if spec.starts_with("https://") {
            let url = &spec;
            if url.len() > 8192
                || !url
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b":/._~!%&*+,=@-".contains(&byte))
                || !LockEntry::is_public_https_archive(url)
            {
                return Err(
                    "Supply a public HTTPS archive URL without credentials, parent path segments, or CMake syntax.".into(),
                );
            }
            let name = name.unwrap_or_else(|| archive_name(url));
            (name, spec, link, Source::Archive, tag)
        } else if spec
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        {
            return Err("Use HTTPS for archive URLs.".into());
        } else if let Some(package) = registry::lookup(&spec)? {
            let repository = package.repository.clone();
            let tag = tag.or_else(|| Some(package.default_tag.clone()));
            let name = name.unwrap_or_else(|| package.cmake_name.clone());
            let link = link.or_else(|| Some(package.link_target.clone()));
            (name, spec, link, Source::Git { repository }, tag)
        } else {
            return Err(format!(
                "Unknown dependency {spec:?}. Use a registry alias, gh:owner/repo, an HTTPS URL, or --find."
            ));
        };
        validate_identifier(&name, "dependency name", false)?;
        let link_target = link.unwrap_or_else(|| format!("{name}::{name}"));
        validate_identifier(&link_target, "link library", true)?;
        if !matches!(source, Source::Git { .. }) && (tag.is_some() || commit.is_some()) {
            return Err("Use --commit and --tag with Git sources.".into());
        }
        if !matches!(source, Source::Archive) && sha256.is_some() {
            return Err("Use --sha256 with an HTTPS archive URL.".into());
        }
        if let Some(tag) = &tag {
            validate_ref(tag)?;
        }
        let pinned_commit = if let Some(commit) = commit {
            Some(validate_hex(&commit, 40, "--commit")?)
        } else {
            tag.as_deref()
                .filter(|tag| is_hex(tag, 40))
                .map(str::to_ascii_lowercase)
        };
        let tag = tag.filter(|tag| !is_hex(tag, 40));
        let sha256 = sha256
            .map(|hash| validate_hex(&hash, 64, "--sha256"))
            .transpose()?;
        Ok(Self {
            source,
            entry: DeclaredEntry {
                name,
                spec,
                link_target: Some(link_target),
                cmake_target: None,
                visibility: visibility.unwrap_or("PRIVATE").into(),
                components,
                pinned_commit,
                tag,
                sha256,
            },
        })
    }

    pub(super) fn pin(&mut self, host: &dyn Host) -> Result<Option<LockEntry>, String> {
        match &self.source {
            Source::Git { repository } => {
                let commit = match &self.entry.pinned_commit {
                    Some(commit) => commit.clone(),
                    None => {
                        check_online(host, "--commit <sha>")?;
                        resolve_git(host, repository, self.entry.tag.as_deref())?
                    }
                };
                self.entry.pinned_commit = Some(commit.clone());
                Ok(Some(LockEntry::Git(GitEntry {
                    repository: repository.clone(),
                    // CMake uses the commit as GIT_TAG. The human-readable ref stays in declared.
                    tag: Some(commit.clone()),
                    commit,
                })))
            }
            Source::Archive if self.entry.sha256.is_none() => {
                check_online(host, "--sha256 <hex>")?;
                let args = [
                    "-q",
                    "--fail",
                    "--silent",
                    "--location",
                    "--globoff",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "--max-filesize",
                    &MAX_ARCHIVE_BYTES.to_string(),
                    "--",
                    &self.entry.spec,
                ];
                let bytes = run(
                    host,
                    "curl",
                    args.into_iter().map(BString::from).collect(),
                    MAX_ARCHIVE_BYTES,
                )?;
                let entry = UrlEntry::from_bytes(vec![self.entry.spec.clone()], &bytes);
                self.entry.sha256 = Some(entry.sha256.to_hex());
                Ok(Some(LockEntry::Url(entry)))
            }
            _ => Ok(None),
        }
    }
}

fn archive_name(url: &str) -> String {
    let file = url.rsplit('/').next().unwrap_or_default();
    let suffixes = [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".zip", ".tar", ".7z",
    ];
    suffixes
        .iter()
        .find_map(|suffix| file.strip_suffix(suffix))
        .unwrap_or(file)
        .to_owned()
}

fn valid_github_part(part: &str) -> bool {
    !part.contains("..")
        && part
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && part.len() <= 100
}

fn validate_ref(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || value.contains("..")
        || value.starts_with('-')
        || value.ends_with('.')
        || value
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./+-".contains(&byte))
    {
        return Err(format!(
            "Invalid Git ref {value:?}. Supply a safe tag or a full commit SHA."
        ));
    }
    Ok(())
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_hex(value: &str, len: usize, option: &str) -> Result<String, String> {
    if !is_hex(value, len) {
        return Err(format!("{option} requires {len} hexadecimal characters."));
    }
    Ok(value.to_ascii_lowercase())
}

fn check_online(host: &dyn Host, pin_flag: &str) -> Result<(), String> {
    for key in ["WEFTI_OFFLINE", "WEFTI_FETCH_OFFLINE"] {
        if host
            .env_get(key.as_bytes())
            .is_some_and(|value| value == "1")
        {
            return Err(format!("{key} disables network access. Supply {pin_flag}."));
        }
    }
    Ok(())
}

fn resolve_git(host: &dyn Host, repository: &str, tag: Option<&str>) -> Result<String, String> {
    let reference = tag.map_or_else(|| "HEAD".to_owned(), |tag| format!("refs/tags/{tag}"));
    let peeled = format!("{reference}^{{}}");
    let mut args = vec!["ls-remote".into(), "--".into(), repository.into()];
    if tag.is_some() {
        args.push(peeled.as_str().into());
    }
    args.push(reference.as_str().into());
    let bytes = run(host, "git", args, 64 * 1024)?;
    let output = std::str::from_utf8(&bytes).map_err(|_| "Git returned an invalid ref list.")?;
    let mut direct = None;
    let mut dereferenced = None;
    for (sha, name) in output.lines().filter_map(|line| line.split_once('\t')) {
        if !is_hex(sha, 40) {
            continue;
        }
        if name == peeled {
            dereferenced = Some(sha);
        } else if name == reference {
            direct = Some(sha);
        }
    }
    dereferenced.or(direct).map(str::to_ascii_lowercase).ok_or_else(|| {
        format!("Git did not return a commit for {reference}. Check the ref or supply --commit <sha>.")
    })
}

fn run(
    host: &dyn Host,
    program: &str,
    args: Vec<BString>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut env = host.env_all();
    if program == "git" {
        env.retain(|(key, _)| key != "GIT_TERMINAL_PROMPT");
        env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
    }
    let result = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.into(),
                    args,
                }],
                cwd: host.initial_cwd(),
                env,
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(60)),
                tee: false,
                default_error_mode: false,
            },
            limit,
        )
        .map_err(|error| error.to_string())?;
    match result.results.as_slice() {
        [ProcessResult::Exited(0)] if result.stdout.len() <= limit => Ok(result.stdout),
        [ProcessResult::SpawnFailed(error)] => Err(format!("Cannot start {program}. {error}")),
        [ProcessResult::TimedOut] => Err(format!("{program} exceeded the time limit.")),
        _ => Err(format!(
            "{program} could not resolve the dependency. Check the source or supply an explicit pin."
        )),
    }
}
