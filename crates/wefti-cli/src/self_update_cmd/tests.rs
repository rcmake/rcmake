use std::sync::{Arc, Mutex};

use wefti_archive::{ArchiveFormat, CreateOptions, create_archive};
use wefti_host::{HostResult, PureHost, ReadRange, RunOutput};

use super::*;
use crate::driver_tests::fixture_path;

#[test]
fn a_backup_marker_metadata_error_stops_staging_cleanup() -> HostResult<()> {
    use std::io::ErrorKind;

    let staging = Path::new(fixture_path!("/work/staging"));
    let host = PureHost::new(
        PathBuf::from(fixture_path!("/work")),
        PathBuf::from(fixture_path!("/work/wefti")),
    );
    host.seed_file(staging, b"keep")?;
    let backup = staging.join("backup");
    let error = checked_exists(&host, &backup).expect_err("metadata must fail");
    assert_eq!(error.kind, ErrorKind::NotADirectory);
    let message = prepare_staging(&host, staging).expect_err("staging must stop");
    assert!(message.starts_with(&format!("Cannot check {}.", show(&backup))));
    assert_eq!(host.read_regular(staging, 4)?, b"keep");
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Os {
    Mac,
    Windows,
}

/// What the scripted network and the scripted binaries do.
#[derive(Default)]
struct Script {
    sums: String,
    archive: Vec<u8>,
    sums_exit: i32,
    archive_exit: i32,
    staged_fails: bool,
    installed_fails: bool,
    urls: Vec<String>,
    programs: Vec<String>,
    version: String,
}

struct Fixture {
    host: Arc<PureHost>,
    script: Arc<Mutex<Script>>,
    prefix: PathBuf,
    version: String,
    archive_name: String,
    os: Os,
}

impl Fixture {
    /// An installed Wefti under `/usr/local` (or `/win/wefti`) and a published release.
    fn new(os: Os, version: &str) -> Self {
        let prefix = match os {
            Os::Mac => fixture_path!("/usr/local"),
            Os::Windows => fixture_path!("/win/wefti"),
        };
        let engine = match os {
            Os::Mac => format!("{prefix}/bin/wefti"),
            Os::Windows => format!("{prefix}/bin/wefti.exe"),
        };
        Self::with_exe(os, version, prefix, &engine)
    }

    fn with_exe(os: Os, version: &str, prefix: &str, exe: &str) -> Self {
        let host = Arc::new(PureHost::new(
            PathBuf::from(fixture_path!("/work")),
            PathBuf::from(exe),
        ));
        let mut system = host.system();
        match os {
            Os::Mac => {
                system.sysname = BString::from("Darwin");
                system.machine = BString::from("arm64");
            }
            Os::Windows => {
                system.sysname = BString::from("Windows");
                system.machine = BString::from("AMD64");
            }
        }
        host.set_system(system).unwrap();
        let (target, extension) = match os {
            Os::Mac => ("aarch64-apple-darwin", "tar.gz"),
            Os::Windows => ("x86_64-pc-windows-msvc", "zip"),
        };
        let archive_name = format!("wefti-{version}-{target}.{extension}");
        let fixture = Self {
            host,
            script: Arc::new(Mutex::new(Script {
                version: version.to_owned(),
                ..Script::default()
            })),
            prefix: PathBuf::from(prefix),
            version: version.to_owned(),
            archive_name,
            os,
        };
        fixture.seed_install(exe);
        fixture.publish(&format!("wefti-{version}-{target}"), None);
        fixture.script_handler();
        fixture
    }

    fn engine_name(&self) -> &'static str {
        if self.os == Os::Windows {
            "wefti.exe"
        } else {
            "wefti"
        }
    }

    fn put(&self, file: &Path, bytes: &[u8]) {
        self.host.seed_file(file, bytes).unwrap();
        self.host.set_permissions(file, 0o755).unwrap();
    }

    fn curl(&self) -> PathBuf {
        path::to_native(match self.os {
            Os::Mac => b"/usr/bin/curl",
            Os::Windows => b"C:/Windows/System32/curl.exe",
        })
    }

    fn seed_install(&self, exe: &str) {
        self.put(Path::new(exe), b"old-engine");
        match self.os {
            Os::Mac => {
                self.put(&self.prefix.join("bin/wefti-verify"), b"old-verify");
            }
            Os::Windows => {
                self.put(&self.prefix.join("bin/wefti-verify.exe"), b"old-verify");
                self.put(&self.prefix.join("bin/cmake.exe"), b"old-launcher");
                self.put(&self.prefix.join("bin/wefti-shim.exe"), b"old-launcher");
            }
        }
        self.put(
            &self.prefix.join("share/cmake-4.5/Modules/old.cmake"),
            b"old",
        );
        self.put(
            &self.prefix.join("share/cmake-4.5").join(MARKER_NAME),
            b"Managed by wefti.\n",
        );
        self.put(
            &self.prefix.join("share/zsh/site-functions/_wefti"),
            b"old-comp",
        );
    }

    /// Build the release archive and the digest file.
    fn publish(&self, top_dir: &str, digest: Option<&str>) {
        let fixture = Path::new(fixture_path!("/fixture"));
        let root = fixture.join(top_dir);
        let bin = root.join("bin");
        self.put(&bin.join(self.engine_name()), b"new-engine");
        match self.os {
            Os::Mac => self.put(&bin.join("wefti-verify"), b"new-verify"),
            Os::Windows => {
                self.put(&bin.join("wefti-verify.exe"), b"new-verify");
                for launcher in ["cmake.exe", "ctest.exe", "cpack.exe", "wefti-shim.exe"] {
                    self.put(&bin.join(launcher), b"new-launcher");
                }
            }
        }
        self.put(&root.join("share/cmake-4.5/Modules/CMake.cmake"), b"new");
        self.put(&root.join("share/zsh/site-functions/_wefti"), b"new-comp");
        let archive = fixture.join(&self.archive_name);
        let options = CreateOptions {
            format: if self.os == Os::Mac {
                ArchiveFormat::TarGz
            } else {
                ArchiveFormat::Zip
            },
            mtime: None,
            compression_level: None,
            verbose: false,
        };
        create_archive(
            self.host.as_ref(),
            &archive,
            fixture,
            &[PathBuf::from(top_dir)],
            &options,
        )
        .unwrap();
        let bytes = self
            .host
            .read(&archive, ReadRange::All { limit: 1 << 24 })
            .unwrap();
        let real = HashAlgo::Sha256.hex_digest(&bytes);
        let mut script = self.script.lock().unwrap();
        script.sums = format!(
            "{}  wefti-{}-x86_64-unknown-linux-gnu.tar.gz\n{}  {}\n",
            "a".repeat(64),
            self.version,
            digest.unwrap_or(&real),
            self.archive_name
        );
        script.archive = bytes;
    }

    fn script_handler(&self) {
        let script = Arc::clone(&self.script);
        let staging = self.prefix.join(STAGING_NAME);
        self.host
            .set_command_handler(move |host, request, _| -> HostResult<RunOutput> {
                let stage = request.pipeline.first().unwrap();
                let program = String::from_utf8_lossy(stage.program.as_slice()).into_owned();
                let mut script = script.lock().unwrap();
                script.programs.push(program.clone());
                let mut output = RunOutput::default();
                if program.ends_with("curl") || program.ends_with("curl.exe") {
                    let Input::Bytes(config) = &request.stdin else {
                        panic!("curl needs a config on stdin");
                    };
                    let config = String::from_utf8_lossy(config).into_owned();
                    let url = config
                        .strip_prefix("url = \"")
                        .and_then(|rest| rest.strip_suffix("\"\n"))
                        .unwrap()
                        .to_owned();
                    script.urls.push(url.clone());
                    let args: Vec<String> = stage
                        .args
                        .iter()
                        .map(|arg| String::from_utf8_lossy(arg.as_slice()).into_owned())
                        .collect();
                    for flag in ["--proto", "--proto-redir"] {
                        let at = args.iter().position(|arg| arg == flag).unwrap();
                        assert_eq!(args.get(at + 1).map(String::as_str), Some("=https"));
                    }
                    assert_eq!(args.first().map(String::as_str), Some("--disable"));
                    assert!(args.contains(&"--connect-timeout".to_owned()));
                    assert!(args.contains(&"--max-time".to_owned()));
                    assert!(!config.contains("http://"));
                    if url.ends_with(SUMS_NAME) {
                        if script.sums_exit == 0 {
                            output.stdout = script.sums.clone().into_bytes();
                        }
                        output.results = vec![ProcessResult::Exited(script.sums_exit)];
                    } else {
                        if script.archive_exit == 0 {
                            let at = args.iter().position(|arg| arg == "--output").unwrap();
                            let file = args.get(at + 1).unwrap();
                            host.write(Path::new(file), &script.archive, WriteMode::Truncate)
                                .unwrap();
                        }
                        output.results = vec![ProcessResult::Exited(script.archive_exit)];
                    }
                } else {
                    let staged = Path::new(&program).starts_with(&staging);
                    let fails = if staged {
                        script.staged_fails
                    } else {
                        script.installed_fails
                    };
                    if fails {
                        output.results = vec![ProcessResult::Exited(3)];
                    } else {
                        output.results = vec![ProcessResult::Exited(0)];
                        output.stdout =
                            format!("cmake version 4.5.1\nwefti {}\n", script.version).into_bytes();
                    }
                }
                Ok(output)
            })
            .unwrap();
        self.put(&self.curl(), b"curl");
    }

    fn invoke(&self, args: &[&str]) -> i32 {
        let args: Vec<BString> = args.iter().map(|arg| BString::from(*arg)).collect();
        run(None, &args, self.host.as_ref())
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(self.host.stream_bytes(Stream::Stdout).as_slice()).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(self.host.stream_bytes(Stream::Stderr).as_slice()).into_owned()
    }

    fn read(&self, relative: &str) -> Vec<u8> {
        self.host
            .read(
                &self.prefix.join(relative),
                ReadRange::All { limit: 1 << 20 },
            )
            .unwrap()
    }

    fn gone(&self, relative: &str) -> bool {
        self.host
            .metadata(&self.prefix.join(relative), Follow::No)
            .is_err()
    }

    fn urls(&self) -> Vec<String> {
        self.script.lock().unwrap().urls.clone()
    }

    fn assert_old_install_untouched(&self) {
        let engine = format!("bin/{}", self.engine_name());
        assert_eq!(self.read(&engine), b"old-engine");
        assert_eq!(self.read("share/cmake-4.5/Modules/old.cmake"), b"old");
        assert_eq!(self.read("share/zsh/site-functions/_wefti"), b"old-comp");
        assert!(self.gone("share/cmake-4.5/Modules/CMake.cmake"));
        assert!(self.gone(STAGING_NAME));
        assert!(self.gone(&format!("bin/{}.old", self.engine_name())));
    }
}

const NEWER: &str = "9.9.9";

fn argv(args: &[&str]) -> Vec<BString> {
    args.iter().map(|arg| BString::from(*arg)).collect()
}

#[test]
fn help_and_bad_arguments_use_the_documented_exit_codes() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    assert_eq!(fixture.invoke(&["--help"]), 0);
    assert!(fixture.stdout().starts_with("Usage: wefti self-update"));
    assert_eq!(fixture.invoke(&["--bogus"]), 2);
    assert_eq!(fixture.invoke(&["--version"]), 2);
    assert_eq!(fixture.invoke(&["--version", "latest"]), 2);
    assert!(fixture.urls().is_empty());
}

#[test]
fn version_arguments_accept_a_leading_v_and_the_equals_form() {
    let Ok(Invocation::Run(options)) =
        parse(&argv(&["--version=v1.2.3-rc.1", "--force", "--check"]))
    else {
        panic!("expected options");
    };
    assert_eq!(options.version.as_deref(), Some("1.2.3-rc.1"));
    assert!(options.force && options.check);
    for bad in ["1.2", "1.2.3.4", "1.2.x", "../1.2.3", "1.2.3-", "1.2.3 4"] {
        assert!(normalize_version(bad).is_none(), "{bad}");
    }
}

#[test]
fn versions_compare_by_number_and_a_prerelease_comes_first() {
    assert_eq!(compare_versions("0.3.1", "0.3.0"), Ordering::Greater);
    assert_eq!(compare_versions("0.10.0", "0.9.9"), Ordering::Greater);
    assert_eq!(compare_versions("1.0.0", "1.0.0"), Ordering::Equal);
    assert_eq!(compare_versions("1.0.0-rc.1", "1.0.0"), Ordering::Less);
    assert_eq!(compare_versions("1.0.0", "1.0.0-rc.1"), Ordering::Greater);
    assert_eq!(compare_versions("1.0.0+build", "1.0.0"), Ordering::Equal);
}

#[test]
fn package_managers_get_a_refusal_with_their_own_command() {
    for (exe, command) in [
        (
            fixture_path!("/opt/homebrew/Cellar/wefti/0.3.0/bin/wefti"),
            "brew upgrade wefti",
        ),
        (
            fixture_path!("/usr/local/homebrew/bin/wefti"),
            "brew upgrade wefti",
        ),
        (
            fixture_path!("/Users/u/scoop/apps/wefti/current/bin/wefti.exe"),
            "scoop update wefti",
        ),
        (
            fixture_path!(
                "/Users/u/AppData/Local/Microsoft/WinGet/Packages/Wefti.Wefti_x/wefti.exe"
            ),
            "winget upgrade Wefti.Wefti",
        ),
        (
            fixture_path!("/nix/store/abc-wefti-0.3.0/bin/wefti"),
            "nix profile upgrade wefti",
        ),
        (
            fixture_path!("/usr/lib/python3/site-packages/wefti/bin/wefti"),
            "pip install -U wefti",
        ),
    ] {
        let fixture = Fixture::with_exe(Os::Mac, NEWER, fixture_path!("/prefix"), exe);
        assert_eq!(fixture.invoke(&[]), 1, "{exe}");
        let message = fixture.stderr();
        assert!(message.contains(command), "{exe}: {message}");
        assert!(
            message.contains("Update it with this command."),
            "{message}"
        );
        assert!(
            fixture.urls().is_empty(),
            "{exe}: the command must not use the network"
        );
        assert!(fixture.gone(STAGING_NAME));
    }
}

#[test]
fn a_symlink_into_a_package_manager_directory_is_refused() {
    let fixture = Fixture::with_exe(
        Os::Mac,
        NEWER,
        fixture_path!("/prefix"),
        fixture_path!("/usr/local/bin/wefti"),
    );
    fixture.put(
        Path::new(fixture_path!("/opt/homebrew/Cellar/wefti/0.3.0/bin/wefti")),
        b"engine",
    );
    fixture
        .host
        .remove_file(Path::new(fixture_path!("/usr/local/bin/wefti")))
        .unwrap();
    fixture
        .host
        .symlink(
            Path::new(fixture_path!("/opt/homebrew/Cellar/wefti/0.3.0/bin/wefti")),
            Path::new(fixture_path!("/usr/local/bin/wefti")),
        )
        .unwrap();
    assert_eq!(fixture.invoke(&["--check"]), 1);
    assert!(fixture.stderr().contains("brew upgrade wefti"));
    assert!(fixture.urls().is_empty());
}

#[test]
fn check_shows_both_versions_and_changes_nothing() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    assert_eq!(fixture.invoke(&["--check"]), 0, "{}", fixture.stderr());
    let text = fixture.stdout();
    assert!(
        text.contains(&format!("Current version  {CURRENT_VERSION}\n")),
        "{text}"
    );
    assert!(
        text.contains(&format!("Latest version   {NEWER}\n")),
        "{text}"
    );
    assert!(text.contains("An update is available."), "{text}");
    assert_eq!(
        fixture.urls(),
        ["https://github.com/wefti/wefti/releases/latest/download/SHA256SUMS.txt"]
    );
    fixture.assert_old_install_untouched();
}

#[test]
fn check_reports_an_up_to_date_install() {
    let fixture = Fixture::new(Os::Mac, CURRENT_VERSION);
    assert_eq!(fixture.invoke(&["--check"]), 0);
    assert!(fixture.stdout().contains("Wefti is up to date."));
    assert_eq!(fixture.urls().len(), 1);
}

#[test]
fn an_up_to_date_install_downloads_nothing_unless_forced() {
    let fixture = Fixture::new(Os::Mac, CURRENT_VERSION);
    assert_eq!(fixture.invoke(&[]), 0);
    assert!(
        fixture
            .stdout()
            .contains(&format!("Wefti {CURRENT_VERSION} is up to date."))
    );
    assert_eq!(fixture.urls().len(), 1, "only the digest file");
    fixture.assert_old_install_untouched();

    assert_eq!(fixture.invoke(&["--force"]), 0, "{}", fixture.stderr());
    assert_eq!(fixture.urls().len(), 3);
    assert_eq!(fixture.read("bin/wefti"), b"new-engine");
}

#[test]
fn an_older_latest_release_is_not_installed_unless_asked() {
    let fixture = Fixture::new(Os::Mac, "0.0.1");
    assert_eq!(fixture.invoke(&[]), 0);
    assert!(fixture.stdout().contains("older than your version"));
    assert_eq!(fixture.urls().len(), 1);
    fixture.assert_old_install_untouched();
}

#[test]
fn an_explicit_version_reads_the_tagged_release() {
    let fixture = Fixture::new(Os::Mac, "0.0.1");
    assert_eq!(
        fixture.invoke(&["--version", "v0.0.1"]),
        0,
        "{}",
        fixture.stderr()
    );
    assert_eq!(
        fixture.urls(),
        [
            "https://github.com/wefti/wefti/releases/download/v0.0.1/SHA256SUMS.txt".to_owned(),
            format!(
                "https://github.com/wefti/wefti/releases/download/v0.0.1/{}",
                fixture.archive_name
            ),
        ]
    );
    assert_eq!(fixture.read("bin/wefti"), b"new-engine");
}

#[test]
fn an_explicit_version_missing_from_the_digest_file_fails() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    assert_eq!(fixture.invoke(&["--version", "1.2.3"]), 1);
    assert!(
        fixture
            .stderr()
            .contains("Release 1.2.3 has no archive for aarch64-apple-darwin.")
    );
    fixture.assert_old_install_untouched();
}

#[test]
fn a_verified_update_replaces_every_managed_file() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let lock = fixture.prefix.join(LOCK_NAME);
    let guard = fixture.host.lock_file(&lock, None).unwrap();
    let lock_inode = fixture.host.metadata(&lock, Follow::No).unwrap().ino;
    drop(guard);
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    assert_eq!(fixture.read("bin/wefti"), b"new-engine");
    assert_eq!(fixture.read("bin/wefti-verify"), b"new-verify");
    assert_eq!(fixture.read("share/cmake-4.5/Modules/CMake.cmake"), b"new");
    assert!(fixture.gone("share/cmake-4.5/Modules/old.cmake"));
    assert_eq!(fixture.read("share/zsh/site-functions/_wefti"), b"new-comp");
    let marker =
        String::from_utf8(fixture.read(&format!("share/cmake-4.5/{MARKER_NAME}"))).unwrap();
    let verify = HashAlgo::Sha256.hex_digest(b"new-verify");
    assert_eq!(
        marker,
        format!("Managed by wefti.\nverify_sha256={verify}\n")
    );
    assert!(fixture.gone(STAGING_NAME));
    assert_eq!(
        fixture.host.metadata(&lock, Follow::No).unwrap().ino,
        lock_inode
    );
    assert!(fixture.host.lock_file(&lock, Some(Duration::ZERO)).is_ok());
    let text = fixture.stdout();
    assert!(
        text.contains(&format!("Updated Wefti from {CURRENT_VERSION} to {NEWER}.")),
        "{text}"
    );
    assert!(text.contains(&format!(
        "gh attestation verify {} --repo wefti/wefti",
        fixture.archive_name
    )));
    assert!(text.contains("The SHA-256 digest matches."));
}

#[test]
fn the_new_binary_runs_before_and_after_the_swap() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    let programs = fixture.script.lock().unwrap().programs.clone();
    let runs: Vec<_> = programs
        .iter()
        .map(Path::new)
        .filter(|p| {
            p.file_name()
                .is_some_and(|name| name == fixture.engine_name())
        })
        .collect();
    assert_eq!(runs.len(), 2);
    assert!(
        runs[0].starts_with(fixture.prefix.join(STAGING_NAME)),
        "{runs:?}"
    );
    assert_eq!(
        runs[1],
        fixture.prefix.join("bin").join(fixture.engine_name())
    );
}

#[test]
fn a_digest_mismatch_leaves_the_install_untouched() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.publish(
        &format!("wefti-{NEWER}-aarch64-apple-darwin"),
        Some(&"0".repeat(64)),
    );
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture.stderr().contains("does not match"),
        "{}",
        fixture.stderr()
    );
    assert!(!fixture.stdout().contains("Updated Wefti"));
    fixture.assert_old_install_untouched();
}

#[test]
fn a_digest_that_differs_only_in_case_still_matches() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    {
        let mut script = fixture.script.lock().unwrap();
        let real = HashAlgo::Sha256.hex_digest(&script.archive);
        script.sums = script.sums.replace(&real, &real.to_ascii_uppercase());
        assert!(script.sums.contains(&real.to_ascii_uppercase()));
    }
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
}

#[test]
fn an_archive_with_the_wrong_layout_is_rejected() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.publish("something-else", None);
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture.stderr().contains("unexpected layout"),
        "{}",
        fixture.stderr()
    );
    fixture.assert_old_install_untouched();
}

#[test]
fn a_new_binary_that_fails_its_version_check_is_never_installed() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.script.lock().unwrap().staged_fails = true;
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture.stderr().contains("The new binary failed to run."),
        "{}",
        fixture.stderr()
    );
    fixture.assert_old_install_untouched();
}

#[test]
fn a_failed_check_after_the_swap_restores_the_old_files() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.script.lock().unwrap().installed_fails = true;
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture.stderr().contains("Wefti restored the old files."),
        "{}",
        fixture.stderr()
    );
    assert_eq!(fixture.read("bin/wefti-verify"), b"old-verify");
    fixture.assert_old_install_untouched();
}

#[test]
fn a_swap_error_restores_the_files_that_already_moved() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    // A directory where the completion file must go makes the last swap fail.
    fixture
        .host
        .remove_file(Path::new(fixture_path!(
            "/usr/local/share/zsh/site-functions/_wefti"
        )))
        .unwrap();
    fixture
        .host
        .create_dir_all(Path::new(fixture_path!(
            "/usr/local/share/zsh/site-functions/_wefti/keep"
        )))
        .unwrap();
    assert_eq!(
        fixture.invoke(&[]),
        0,
        "a directory is not a managed file, so the update skips it"
    );
    assert!(
        fixture
            .host
            .metadata(
                Path::new(fixture_path!(
                    "/usr/local/share/zsh/site-functions/_wefti/keep"
                )),
                Follow::No
            )
            .is_ok()
    );

    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.put(
        Path::new(fixture_path!("/usr/local/.wefti-update/new/a")),
        b"staged",
    );
    let items = vec![
        Item {
            source: PathBuf::from(fixture_path!("/usr/local/.wefti-update/new/a")),
            target: PathBuf::from(fixture_path!("/usr/local/bin/wefti")),
            backup: PathBuf::from(fixture_path!("/usr/local/.wefti-update/backup/bin/wefti")),
        },
        Item {
            source: PathBuf::from(fixture_path!("/missing/source")),
            target: PathBuf::from(fixture_path!("/usr/local/bin/wefti-verify")),
            backup: PathBuf::from(fixture_path!(
                "/usr/local/.wefti-update/backup/bin/wefti-verify"
            )),
        },
    ];
    let error = swap_all(fixture.host.as_ref(), &items).err().unwrap();
    assert!(
        error.message.contains("Wefti restored the old files."),
        "{}",
        error.message
    );
    assert!(!error.backups_needed);
    assert_eq!(fixture.read("bin/wefti"), b"old-engine");
    assert_eq!(fixture.read("bin/wefti-verify"), b"old-verify");
}

#[test]
fn a_restore_failure_keeps_the_mid_swap_backup() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let staging = fixture.prefix.join(STAGING_NAME);
    let target = fixture.prefix.join("bin/wefti-verify");
    let backup = staging.join("backup/bin/wefti-verify");
    let item = Item {
        source: staging.join("missing"),
        target: target.clone(),
        backup: backup.clone(),
    };
    let mut placed = Vec::new();
    let result = swap_item(fixture.host.as_ref(), &item, &mut placed);
    let Err(message) = result else {
        panic!("the staged replacement is missing");
    };
    assert_eq!(placed.len(), 1);
    fixture.host.create_dir_all(&target).unwrap();
    let failure = Failure::after_rollback(fixture.host.as_ref(), message, &placed);
    assert!(failure.backups_needed);
    let message = finish_staging(fixture.host.as_ref(), &staging, Err(failure)).unwrap_err();
    assert!(
        message.contains("could not restore every file"),
        "{message}"
    );
    assert!(!message.contains("restored the old files"), "{message}");
    assert_eq!(
        fixture
            .host
            .read(&backup, ReadRange::All { limit: 1024 })
            .unwrap(),
        b"old-verify"
    );
}

#[test]
fn unmarked_data_is_kept_unless_forced() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture
        .host
        .remove_file(&fixture.prefix.join("share/cmake-4.5").join(MARKER_NAME))
        .unwrap();
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    assert_eq!(fixture.read("bin/wefti"), b"new-engine");
    assert_eq!(fixture.read("share/cmake-4.5/Modules/old.cmake"), b"old");
    assert!(fixture.gone("share/cmake-4.5/Modules/CMake.cmake"));
    assert!(
        fixture
            .stdout()
            .contains("Kept share/cmake-4.5 because Wefti did not create it.")
    );

    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture
        .host
        .remove_file(&fixture.prefix.join("share/cmake-4.5").join(MARKER_NAME))
        .unwrap();
    assert_eq!(fixture.invoke(&["--force"]), 0, "{}", fixture.stderr());
    assert!(fixture.gone("share/cmake-4.5/Modules/old.cmake"));
    assert_eq!(fixture.read("share/cmake-4.5/Modules/CMake.cmake"), b"new");
}

#[test]
fn data_that_the_install_does_not_have_is_not_added() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture
        .host
        .remove_dir_all(&fixture.prefix.join("share/cmake-4.5"))
        .unwrap();
    fixture
        .host
        .remove_file(&fixture.prefix.join("share/zsh/site-functions/_wefti"))
        .unwrap();
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    assert!(fixture.gone("share/cmake-4.5"));
    assert!(fixture.gone("share/zsh/site-functions/_wefti"));
    assert_eq!(fixture.read("bin/wefti"), b"new-engine");
}

#[test]
fn a_second_update_cannot_run_at_the_same_time() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let guard = fixture
        .host
        .lock_file(&fixture.prefix.join(LOCK_NAME), None)
        .unwrap();
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(fixture.stderr().contains("Another self-update is running."));
    drop(guard);
    assert_eq!(fixture.read("bin/wefti"), b"old-engine");
}

#[test]
fn an_earlier_update_that_left_backups_is_not_overwritten() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let staging = fixture.prefix.join(STAGING_NAME);
    let backup = staging.join("backup/bin/wefti");
    fixture.put(&backup, b"saved");
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture
            .stderr()
            .contains(&format!("Its backups are in {}.", show(&staging)))
    );
    assert_eq!(fixture.host.read_regular(&backup, 100).unwrap(), b"saved");
}

#[test]
fn network_failures_give_a_plain_message_and_change_nothing() {
    for (exit, message) in [
        (6, "could not find the server"),
        (7, "could not connect"),
        (22, "no such file"),
        (28, "timed out"),
        (60, "TLS"),
        (99, "could not finish"),
    ] {
        let fixture = Fixture::new(Os::Mac, NEWER);
        fixture.script.lock().unwrap().sums_exit = exit;
        assert_eq!(fixture.invoke(&[]), 1);
        assert!(
            fixture.stderr().contains(message),
            "{exit}: {}",
            fixture.stderr()
        );
        fixture.assert_old_install_untouched();
    }
    let fixture = Fixture::new(Os::Mac, NEWER);
    fixture.script.lock().unwrap().archive_exit = 22;
    assert_eq!(fixture.invoke(&[]), 1);
    fixture.assert_old_install_untouched();
}

#[test]
fn a_missing_curl_is_reported() {
    for os in [Os::Mac, Os::Windows] {
        let fixture = Fixture::new(os, NEWER);
        fixture.host.remove_file(&fixture.curl()).unwrap();
        assert_eq!(fixture.invoke(&[]), 1);
        assert!(fixture.stderr().contains("curl was not found"));
    }
}

#[test]
fn an_unknown_platform_is_reported() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let mut system = fixture.host.system();
    system.sysname = BString::from("FreeBSD");
    fixture.host.set_system(system).unwrap();
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(
        fixture
            .stderr()
            .contains("No release archive exists for FreeBSD on arm64.")
    );
    assert!(fixture.urls().is_empty());
}

#[test]
fn the_binary_must_sit_in_a_bin_directory() {
    let fixture = Fixture::with_exe(
        Os::Mac,
        NEWER,
        fixture_path!("/opt/x"),
        fixture_path!("/opt/x/wefti"),
    );
    assert_eq!(fixture.invoke(&[]), 1);
    assert!(fixture.stderr().contains("not in a bin directory"));
    assert_eq!(
        fixture.invoke(&["--check"]),
        0,
        "--check needs no install prefix"
    );
}

#[test]
fn windows_updates_the_exe_through_an_old_copy_and_removes_it_after_success() {
    let fixture = Fixture::new(Os::Windows, NEWER);
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    assert_eq!(fixture.read("bin/wefti.exe"), b"new-engine");
    assert_eq!(fixture.read("bin/cmake.exe"), b"new-launcher");
    assert_eq!(fixture.read("bin/wefti-verify.exe"), b"new-verify");
    assert!(fixture.gone("bin/wefti.exe.old"));
    assert!(fixture.gone("bin/cmake.exe.old"));
    assert!(fixture.gone(STAGING_NAME));
    assert!(
        fixture
            .urls()
            .last()
            .unwrap()
            .ends_with("x86_64-pc-windows-msvc.zip")
    );
}

#[test]
fn windows_updates_only_owned_aliases_and_records_the_new_shim_digest() {
    let fixture = Fixture::new(Os::Windows, NEWER);
    fixture.put(&fixture.prefix.join("bin/cmake.exe"), b"foreign-cmake");
    fixture.put(&fixture.prefix.join("bin/ctest.exe"), b"previous-shim");
    let old_shim = HashAlgo::Sha256.hex_digest(b"previous-shim");
    fixture.put(
        &fixture.prefix.join(DATA_DIR).join(MARKER_NAME),
        format!("Managed by wefti.\nshim_sha256={old_shim}\n").as_bytes(),
    );
    assert_eq!(fixture.invoke(&[]), 0, "{}", fixture.stderr());
    assert_eq!(fixture.read("bin/cmake.exe"), b"foreign-cmake");
    assert_eq!(fixture.read("bin/ctest.exe"), b"new-launcher");
    assert!(fixture.gone("bin/cpack.exe"));
    let marker = String::from_utf8(fixture.read(&format!("{DATA_DIR}/{MARKER_NAME}"))).unwrap();
    let shim = HashAlgo::Sha256.hex_digest(b"new-launcher");
    let verify = HashAlgo::Sha256.hex_digest(b"new-verify");
    assert_eq!(
        marker,
        format!("Managed by wefti.\nverify_sha256={verify}\nshim_sha256={shim}\n")
    );
}

#[test]
fn posix_keeps_a_foreign_alias_and_a_wefti_symlink() {
    let fixture = Fixture::new(Os::Mac, NEWER);
    let bin = fixture.prefix.join("bin");
    fixture.put(&bin.join("cmake"), b"foreign-cmake");
    fixture
        .host
        .symlink(Path::new("wefti"), &bin.join("ctest"))
        .unwrap();
    let package = fixture.prefix.join("package");
    for file in ["cmake", "ctest", "cpack", "wefti"] {
        fixture.put(&package.join("bin").join(file), b"replacement");
    }
    let install = locate_install(fixture.host.as_ref()).unwrap();
    let items = plan_items(
        fixture.host.as_ref(),
        &install,
        &package,
        &fixture.prefix.join(STAGING_NAME),
        false,
    )
    .unwrap();
    assert_eq!(items.len(), 1);
    assert!(swap_all(fixture.host.as_ref(), &items).is_ok());
    assert_eq!(fixture.read("bin/cmake"), b"foreign-cmake");
    assert_eq!(
        fixture.host.read_link(&bin.join("ctest")).unwrap(),
        Path::new("wefti")
    );
    assert_eq!(fixture.read("bin/ctest"), b"replacement");
    assert!(fixture.gone("bin/cpack"));
}

#[test]
fn windows_rolls_back_from_the_old_copy() {
    let fixture = Fixture::new(Os::Windows, NEWER);
    fixture.script.lock().unwrap().installed_fails = true;
    assert_eq!(fixture.invoke(&[]), 1);
    assert_eq!(fixture.read("bin/cmake.exe"), b"old-launcher");
    assert_eq!(fixture.read("bin/wefti-verify.exe"), b"old-verify");
    fixture.assert_old_install_untouched();
}

#[test]
fn digest_lines_for_other_platforms_and_bad_lines_are_ignored() {
    let platform = Platform {
        target: "aarch64-apple-darwin",
        extension: "tar.gz",
    };
    let digest = "b".repeat(64);
    let sums = format!(
        "{a}  wefti-1.0.0-x86_64-apple-darwin.tar.gz\nnot a digest line\n{short}  wefti-1.0.0-aarch64-apple-darwin.tar.gz\n{digest} *wefti-1.0.0-aarch64-apple-darwin.tar.gz\n{digest}  wefti-1.0.0-aarch64-apple-darwin.tar.gz.sha256\n",
        a = "a".repeat(64),
        short = "c".repeat(63),
    );
    let release = parse_sums(&sums, &platform, None).unwrap();
    assert_eq!(release.version, "1.0.0");
    assert_eq!(release.archive, "wefti-1.0.0-aarch64-apple-darwin.tar.gz");
    assert_eq!(release.sha256, digest);
}

#[test]
fn conflicting_digest_lines_are_an_error() {
    let platform = Platform {
        target: "aarch64-apple-darwin",
        extension: "tar.gz",
    };
    let sums = format!(
        "{}  wefti-1.0.0-aarch64-apple-darwin.tar.gz\n{}  wefti-1.0.1-aarch64-apple-darwin.tar.gz\n",
        "a".repeat(64),
        "b".repeat(64)
    );
    assert!(
        parse_sums(&sums, &platform, None)
            .unwrap_err()
            .contains("more than one archive")
    );
    assert_eq!(
        parse_sums(&sums, &platform, Some("1.0.1")).unwrap().version,
        "1.0.1"
    );
    let evil = format!(
        "{}  wefti-../../x-aarch64-apple-darwin.tar.gz\n",
        "a".repeat(64)
    );
    assert!(parse_sums(&evil, &platform, None).is_err());
}

#[test]
fn the_version_check_needs_the_exact_version_on_the_wefti_line() {
    assert!(reports_version(
        b"cmake version 4.5.1\nwefti 0.3.1\n",
        "0.3.1"
    ));
    assert!(reports_version(b"wefti 0.3.1 (abc123)\n", "0.3.1"));
    assert!(!reports_version(b"wefti 0.3.10\n", "0.3.1"));
    assert!(!reports_version(b"cmake version 0.3.1\n", "0.3.1"));
    assert!(!reports_version(b"", "0.3.1"));
}
