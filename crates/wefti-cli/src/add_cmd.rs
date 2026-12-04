// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native dependency commands for CMake projects.

#![forbid(unsafe_code)]

mod edit;
mod registry;
mod resolve;
mod spec;

use std::{path::Path, sync::Arc, time::Duration};

use wefti_base::BString;
use wefti_fetch::LockFile;
use wefti_host::{FileKind, Follow, Host, ReadRange, Stream};
use wefti_language_tools::discovery::{FileStamp, write_atomic_checked};

use edit::Project;
use resolve::Dependency;
use spec::{Action, Options};

const MAX_LISTFILE_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn run_add(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    run(host.as_ref(), args, true)
}

pub(crate) fn run_remove(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    run(host.as_ref(), args, false)
}

fn run(host: &dyn Host, args: &[BString], adding: bool) -> i32 {
    let result = spec::parse(args, adding).and_then(|(options, action)| {
        if matches!(action, Action::Help) {
            let help = if adding {
                spec::ADD_HELP
            } else {
                spec::REMOVE_HELP
            };
            host.write_out(Stream::Stdout, help.as_bytes());
            return Ok(());
        }
        change(host, options, action)
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            let name = if adding { "add" } else { "remove" };
            host.write_out(
                Stream::Stderr,
                format!("wefti {name}: {error}\n").as_bytes(),
            );
            2
        }
    }
}

fn change(host: &dyn Host, options: Options, action: Action) -> Result<(), String> {
    let root = host.initial_cwd();
    let path = root.join("CMakeLists.txt");
    let limit = ReadRange::All {
        limit: MAX_LISTFILE_BYTES,
    };
    let read_source = || {
        host.read(&path, limit).map_err(|error| {
            format!("Cannot read {path:?}. Run this command from your project root. {error}")
        })
    };
    let stamp = source_stamp(host, &path)?;
    let original = read_source()?;
    let project = Project::parse(&original)?;
    let previous = if options.no_lock && matches!(action, Action::Add(_)) {
        None
    } else {
        LockFile::load_project(host, &root).map_err(|error| error.to_string())?
    };
    let mut lock = previous.clone().unwrap_or_default();
    let (edited, message) = match action {
        Action::Add(input) => {
            let requested_visibility = input.visibility;
            let mut dep = Dependency::new(input)?;
            let key = dep.entry.name.to_ascii_lowercase();
            if project.declares(&key) || lock.declared.contains_key(&key) {
                return Err(format!(
                    "Dependency {:?} is already declared.",
                    dep.entry.name
                ));
            }
            let (target_index, target) = project.target(options.target.as_deref())?;
            dep.entry.visibility = project
                .link_visibility(target_index, target, requested_visibility)?
                .into();
            dep.entry.cmake_target = Some(target.to_owned());
            let pin = dep.pin(host)?;
            if !options.no_lock
                && let Some(pin) = pin
            {
                if lock.get(&key).is_some_and(|current| current != &pin) {
                    return Err(format!(
                        "The lockfile already contains a different fetch pin for {:?}.",
                        dep.entry.name
                    ));
                }
                lock.insert(&key, pin).map_err(|error| error.to_string())?;
            }
            let (edited, added_include) = project.add(&dep, target_index, options.no_lock)?;
            let message = format!("Added {} to {target}.", dep.entry.name);
            lock.declared.insert(key, dep.entry);
            lock.added_fetch_content_include |= added_include;
            (edited, message)
        }
        Action::Remove(name) => {
            let name = if project.declares(&name)
                || lock.declared.contains_key(&name.to_ascii_lowercase())
            {
                name
            } else {
                registry::lookup(&name)?.map_or(name, |package| package.cmake_name.clone())
            };
            let key = name.to_ascii_lowercase();
            let entry = lock.declared.remove(&key);
            let recorded_target = entry
                .as_ref()
                .and_then(|entry| entry.cmake_target.as_deref());
            if let (Some(requested), Some(recorded)) = (options.target.as_deref(), recorded_target)
                && requested != recorded
            {
                return Err(format!(
                    "Dependency {name:?} is linked to {recorded:?}. Use --target {recorded}."
                ));
            }
            let target = match (options.target.as_deref(), recorded_target) {
                (None, Some(recorded)) => recorded,
                (requested, _) => project.target(requested)?.1,
            };
            let (edited, keep_include_flag) = project.remove(
                &name,
                target,
                entry.as_ref(),
                lock.added_fetch_content_include,
                previous.is_some(),
            )?;
            lock.added_fetch_content_include = keep_include_flag;
            if let Some(entry) = &entry {
                lock.remove_declared_fetch_entry(entry);
            }
            (edited, format!("Removed {name} from {target}."))
        }
        Action::Help => return Ok(()),
    };
    if options.dry_run {
        host.write_out(Stream::Stdout, &edited);
        return Ok(());
    }
    let _guard = host
        .lock_file(
            &path.with_added_extension("wefti.guard"),
            Some(Duration::from_secs(10)),
        )
        .map_err(|error| format!("Cannot lock CMakeLists.txt for editing. {error}"))?;
    if read_source()? != original {
        return Err("CMakeLists.txt changed during the edit. Run the command again.".into());
    }
    write_atomic_checked(host, &path, &stamp, &edited)?;
    if !options.no_lock
        && let Err(error) = lock.save_project(host, &root, previous.as_ref())
    {
        let restore = source_stamp(host, &path).and_then(|stamp| {
            if read_source()? != edited {
                return Err("CMakeLists.txt changed after publication.".into());
            }
            write_atomic_checked(host, &path, &stamp, &original)
        });
        return Err(match restore {
            Ok(()) => error.to_string(),
            Err(restore) => format!("{error} Cannot restore CMakeLists.txt. {restore}"),
        });
    }
    host.write_out(Stream::Stdout, format!("{message}\n").as_bytes());
    Ok(())
}

fn source_stamp(host: &dyn Host, path: &Path) -> Result<FileStamp, String> {
    let meta = host.metadata_fresh(path, Follow::No).map_err(|error| {
        format!("Cannot read {path:?}. Run this command from your project root. {error}")
    })?;
    if meta.kind == FileKind::Symlink {
        return Err(format!(
            "Refusing to edit the symbolic link {path:?}. Use a regular CMakeLists.txt file."
        ));
    }
    if meta.kind != FileKind::File {
        return Err(format!(
            "Refusing to edit {path:?}. Use a regular CMakeLists.txt file."
        ));
    }
    Ok(FileStamp::from_metadata(&meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_fetch::{ArchiveCache, LockMode, LockSession};
    use wefti_host::{ProcessResult, PureHost, RunOutput};
    use wefti_store::{Digest, Store, StoreConfig};

    const PIN: &str = "40626af88bd7df9a5fb80be7b25ac85b122d6c21";
    const SOURCE: &[u8] =
        b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\nadd_library(app INTERFACE)";

    fn project() -> Result<PureHost, wefti_host::HostError> {
        let root = if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        };
        let root = std::path::PathBuf::from(root);
        let host = PureHost::new(root.clone(), root.join("wefti"));
        host.seed_file(&root.join("CMakeLists.txt"), SOURCE)?;
        Ok(host)
    }

    fn call(host: &PureHost, adding: bool, args: &[&str]) -> i32 {
        run(
            host,
            &args.iter().map(|&arg| arg.into()).collect::<Vec<_>>(),
            adding,
        )
    }

    #[test]
    fn github_tag_prefers_the_peeled_git_ref() -> Result<(), Box<dyn std::error::Error>> {
        let host = project()?;
        host.set_command_handler(|_, request, _| {
            let [command] = request.pipeline.as_slice() else {
                return Err(wefti_host::HostError::unsupported("Expected one process."));
            };
            assert_eq!(command.program, "git");
            assert_eq!(command.args, [
                "ls-remote", "--", "https://github.com/fmtlib/fmt.git", "refs/tags/11.2.0^{}", "refs/tags/11.2.0",
            ]);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: format!("0000000000000000000000000000000000000000\trefs/tags/11.2.0\n{PIN}\trefs/tags/11.2.0^{{}}\n").into_bytes(),
                ..RunOutput::default()
            })
        })?;
        assert_eq!(
            call(&host, true, &["gh:fmtlib/fmt@11.2.0", "--interface"]),
            0
        );
        let lock = LockFile::load_project(&host, &host.initial_cwd())?.ok_or("Missing lock.")?;
        let fmt = lock.declared.get("fmt").ok_or("Missing declaration.")?;
        assert_eq!(fmt.pinned_commit.as_deref(), Some(PIN));
        assert_eq!(fmt.tag.as_deref(), Some("11.2.0"));
        let frozen = LockSession::open(&host, &host.initial_cwd(), LockMode::Frozen)?;
        assert_eq!(
            frozen.git_pin("fmt", "https://github.com/fmtlib/fmt.git", Some(PIN))?,
            Some(PIN)
        );
        let text = host.read(
            &host.initial_cwd().join("CMakeLists.txt"),
            ReadRange::All { limit: 4096 },
        )?;
        assert!(String::from_utf8(text)?.contains(&format!("GIT_TAG {PIN} # 11.2.0")));
        assert_eq!(call(&host, false, &["fmt"]), 0);
        let text = host.read(
            &host.initial_cwd().join("CMakeLists.txt"),
            ReadRange::All { limit: 4096 },
        )?;
        assert_eq!(text, SOURCE);
        assert!(LockFile::load_project(&host, &host.initial_cwd())?.is_none());
        Ok(())
    }

    #[test]
    fn archive_download_records_its_sha256() -> Result<(), Box<dyn std::error::Error>> {
        let host = project()?;
        let url = "https://example.invalid/archive.tar.gz";
        host.set_command_handler(move |_, request, _| {
            let [command] = request.pipeline.as_slice() else {
                return Err(wefti_host::HostError::unsupported("Expected one process."));
            };
            assert_eq!(command.program, "curl");
            assert_eq!(
                command.args.last().map(|arg| arg.as_slice()),
                Some(url.as_bytes())
            );
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: b"archive bytes".to_vec(),
                ..RunOutput::default()
            })
        })?;
        assert_eq!(call(&host, true, &[url, "--interface"]), 0);
        let lock = LockFile::load_project(&host, &host.initial_cwd())?.ok_or("Missing lock.")?;
        let entry = lock.declared.get("archive").ok_or("Missing declaration.")?;
        assert_eq!(
            entry.sha256.as_deref(),
            Some(Digest::hash(b"archive bytes").to_hex().as_str())
        );
        let root = host.initial_cwd();
        let store = Store::new(&host, StoreConfig::new(root.join("cache")))?;
        let cache = ArchiveCache::new(&host, &store);
        let mut frozen = LockSession::open(&host, &root, LockMode::Frozen)?;
        let (archive, _) = frozen.fetch_archive_with(&cache, "archive", url, None, || {
            Ok(b"archive bytes".to_vec())
        })?;
        assert_eq!(archive.bytes, b"archive bytes");
        assert_eq!(call(&host, false, &["archive"]), 0);
        assert!(LockFile::load_project(&host, &root)?.is_none());
        Ok(())
    }

    #[test]
    fn source_edit_rolls_back_when_lock_cannot_be_written() -> Result<(), Box<dyn std::error::Error>>
    {
        let host = project()?;
        let root = host.initial_cwd();
        host.create_dir_all(&root.join("wefti.lock.guard"))?;
        assert_eq!(call(&host, true, &["--find", "Boost", "--interface"]), 2);
        assert_eq!(
            host.read(&root.join("CMakeLists.txt"), ReadRange::All { limit: 4096 })?,
            SOURCE
        );
        assert!(LockFile::load_project(&host, &root)?.is_none());
        Ok(())
    }
}
