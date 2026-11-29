// SPDX-License-Identifier: MIT OR Apache-2.0
//! Zed extension that starts the `rcmake-lsp` language server.

#![forbid(unsafe_code)]

use std::fs;

use zed_extension_api::{
    self as zed, serde_json::Value, settings::LspSettings, Architecture, LanguageServerId,
    LanguageServerInstallationStatus, Os, Result,
};

const SERVER_ID: &str = "rcmake-lsp";
const REPOSITORY: &str = "rcmake/rcmake";
/// Prefix of each download directory in the extension work directory.
const DOWNLOAD_PREFIX: &str = "rcmake-";
/// File that marks a download directory as complete.
const COMPLETE_MARKER: &str = ".complete";
const INSTALL_HINT: &str = "Install rcmake and add rcmake-lsp to PATH, or set \
    `lsp.rcmake-lsp.binary.path` in the Zed settings.";

/// A program and the arguments that make it a language server.
#[derive(Debug, PartialEq, Eq)]
struct Server {
    path: String,
    args: Vec<String>,
}

impl Server {
    /// `rcmake` needs the `lsp` subcommand. `rcmake-lsp` does not.
    fn new(path: String) -> Self {
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
        let name = name.to_ascii_lowercase();
        let args: &[&str] = if name.strip_suffix(".exe").unwrap_or(&name) == "rcmake" {
            &["lsp", "--stdio"]
        } else {
            &["--stdio"]
        };
        Self {
            args: args.iter().map(ToString::to_string).collect(),
            path,
        }
    }
}

/// The release target triple of a platform.
fn target_triple(os: Os, architecture: Architecture) -> Result<&'static str> {
    match (os, architecture) {
        (Os::Mac, Architecture::Aarch64) => Ok("aarch64-apple-darwin"),
        (Os::Mac, Architecture::X8664) => Ok("x86_64-apple-darwin"),
        (Os::Linux, Architecture::X8664) => Ok("x86_64-unknown-linux-gnu"),
        (Os::Linux, Architecture::Aarch64) => Ok("aarch64-unknown-linux-gnu"),
        (Os::Windows, Architecture::X8664) => Ok("x86_64-pc-windows-msvc"),
        (Os::Windows, Architecture::Aarch64) => Ok("aarch64-pc-windows-msvc"),
        (_, Architecture::X86) => Err(format!("rcmake has no 32-bit release. {INSTALL_HINT}")),
    }
}

/// The directory that holds `bin` and `share` in a release archive.
fn package_name(version: &str, triple: &str) -> String {
    format!("{DOWNLOAD_PREFIX}{version}-{triple}")
}

fn archive_name(version: &str, triple: &str, os: Os) -> String {
    let extension = match os {
        Os::Windows => "zip",
        Os::Mac | Os::Linux => "tar.gz",
    };
    format!("{}.{extension}", package_name(version, triple))
}

/// The server of a complete download directory. `share/cmake-4.5` stays next to `bin`,
/// because the server reads the bundled CMake modules from there.
fn downloaded_server(directory: &str, triple: &str, os: Os) -> Option<Server> {
    fs::metadata(format!("{directory}/{COMPLETE_MARKER}")).ok()?;
    let version = directory.strip_prefix(DOWNLOAD_PREFIX)?;
    let bin = format!("{directory}/{}/bin", package_name(version, triple));
    let suffix = if os == Os::Windows { ".exe" } else { "" };
    // `rcmake-lsp` is a link to `rcmake` in the tar archives.
    ["rcmake-lsp", "rcmake"]
        .iter()
        .map(|name| format!("{bin}/{name}{suffix}"))
        .find(|path| fs::metadata(path).is_ok_and(|data| data.is_file()))
        .map(Server::new)
}

fn download_directories() -> Vec<String> {
    let Ok(entries) = fs::read_dir(".") else {
        return Vec::new();
    };
    let mut dirs: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(DOWNLOAD_PREFIX))
        .collect();
    dirs.sort_by(|a, b| b.cmp(a));
    dirs
}

/// Download the latest release, or use the download that is already complete.
fn download(id: &LanguageServerId) -> Result<Server> {
    let (os, architecture) = zed::current_platform();
    let triple = target_triple(os, architecture)?;
    zed::set_language_server_installation_status(
        id,
        &LanguageServerInstallationStatus::CheckingForUpdate,
    );
    let release = zed::latest_github_release(
        REPOSITORY,
        zed::GithubReleaseOptions {
            require_assets: true,
            pre_release: false,
        },
    );
    let release = match release {
        Ok(release) => release,
        // Without a network, an older complete download still works.
        Err(error) => {
            return download_directories()
                .iter()
                .find_map(|directory| downloaded_server(directory, triple, os))
                .ok_or_else(|| {
                    format!("Could not read the rcmake releases: {error}. {INSTALL_HINT}")
                });
        }
    };

    let version = release.version.trim_start_matches('v');
    let directory = format!("{DOWNLOAD_PREFIX}{version}");
    if let Some(server) = downloaded_server(&directory, triple, os) {
        return Ok(server);
    }
    let wanted = archive_name(version, triple, os);
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == wanted)
        .ok_or_else(|| {
            format!(
                "Release {} has no {wanted}. {INSTALL_HINT}",
                release.version
            )
        })?;

    zed::set_language_server_installation_status(
        id,
        &LanguageServerInstallationStatus::Downloading,
    );
    // Remove the remains of a download that stopped before it was complete.
    let _ = fs::remove_dir_all(&directory);
    let kind = match os {
        Os::Windows => zed::DownloadedFileType::Zip,
        Os::Mac | Os::Linux => zed::DownloadedFileType::GzipTar,
    };
    zed::download_file(&asset.download_url, &directory, kind)
        .map_err(|error| format!("Could not download {wanted}: {error}"))?;
    if os != Os::Windows {
        let package = package_name(version, triple);
        for bin_name in ["rcmake", "rcmake-lsp"] {
            let candidate = format!("{directory}/{package}/bin/{bin_name}");
            if fs::metadata(&candidate).is_ok_and(|data| data.is_file()) {
                zed::make_file_executable(&candidate)?;
            }
        }
    }
    fs::write(format!("{directory}/{COMPLETE_MARKER}"), [])
        .map_err(|error| format!("Could not finish the download of {wanted}: {error}"))?;
    let server = downloaded_server(&directory, triple, os)
        .ok_or_else(|| format!("{wanted} has no language server."))?;

    for old in download_directories() {
        if old != directory {
            let _ = fs::remove_dir_all(old);
        }
    }
    Ok(server)
}

struct RcmakeExtension {
    /// The downloaded server of this Zed session, so that each restart does not ask GitHub.
    downloaded: Option<String>,
}

impl RcmakeExtension {
    /// The server from `PATH`, or else from a release download.
    fn discover(&mut self, id: &LanguageServerId, worktree: &zed::Worktree) -> Result<Server> {
        if let Some(path) = worktree
            .which("rcmake-lsp")
            .or_else(|| worktree.which("rcmake"))
        {
            return Ok(Server::new(path));
        }
        if let Some(path) = &self.downloaded {
            if fs::metadata(path).is_ok_and(|data| data.is_file()) {
                return Ok(Server::new(path.clone()));
            }
        }
        let server = download(id)?;
        self.downloaded = Some(server.path.clone());
        zed::set_language_server_installation_status(id, &LanguageServerInstallationStatus::None);
        Ok(server)
    }
}

impl zed::Extension for RcmakeExtension {
    fn new() -> Self {
        Self { downloaded: None }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let binary = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.binary);
        let (path, args, env) = match binary {
            Some(binary) => (binary.path, binary.arguments, binary.env),
            None => (None, None, None),
        };
        let server = match path {
            Some(path) => Server::new(path),
            None => self
                .discover(language_server_id, worktree)
                .inspect_err(|error| {
                    zed::set_language_server_installation_status(
                        language_server_id,
                        &LanguageServerInstallationStatus::Failed(error.clone()),
                    );
                })?,
        };
        Ok(zed::Command {
            command: server.path,
            args: args.unwrap_or(server.args),
            env: env.map(|env| env.into_iter().collect()).unwrap_or_default(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<Value>> {
        Ok(LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.initialization_options))
    }

    fn language_server_workspace_configuration(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<Value>> {
        Ok(LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.settings))
    }
}

zed::register_extension!(RcmakeExtension);

#[cfg(test)]
mod tests {
    use super::{archive_name, downloaded_server, target_triple, Server};
    use zed_extension_api::{Architecture, Os};

    #[test]
    fn rcmake_needs_the_lsp_subcommand() {
        assert_eq!(Server::new("/a/rcmake".into()).args, ["lsp", "--stdio"]);
        assert_eq!(
            Server::new("C:\\a\\RCMAKE.EXE".into()).args,
            ["lsp", "--stdio"]
        );
        assert_eq!(Server::new("/a/rcmake-lsp".into()).args, ["--stdio"]);
        assert_eq!(
            Server::new("C:\\a\\rcmake-lsp.exe".into()).args,
            ["--stdio"]
        );
    }

    #[test]
    fn six_release_archives() {
        let names: Vec<String> = [Os::Mac, Os::Linux, Os::Windows]
            .into_iter()
            .flat_map(|os| [Architecture::Aarch64, Architecture::X8664].map(|arch| (os, arch)))
            .filter_map(|(os, arch)| {
                let triple = target_triple(os, arch).ok()?;
                Some(archive_name("0.3.0", triple, os))
            })
            .collect();
        assert_eq!(
            names,
            [
                "rcmake-0.3.0-aarch64-apple-darwin.tar.gz",
                "rcmake-0.3.0-x86_64-apple-darwin.tar.gz",
                "rcmake-0.3.0-aarch64-unknown-linux-gnu.tar.gz",
                "rcmake-0.3.0-x86_64-unknown-linux-gnu.tar.gz",
                "rcmake-0.3.0-aarch64-pc-windows-msvc.zip",
                "rcmake-0.3.0-x86_64-pc-windows-msvc.zip",
            ]
        );
        assert!(target_triple(Os::Linux, Architecture::X86).is_err());
    }

    #[test]
    fn only_a_complete_download_is_used() -> std::io::Result<()> {
        let directory = "rcmake-0.0.0-test";
        let bin = format!("{directory}/rcmake-0.0.0-test-aarch64-apple-darwin/bin");
        std::fs::create_dir_all(&bin)?;
        std::fs::write(format!("{bin}/rcmake"), [])?;
        let find = || downloaded_server(directory, "aarch64-apple-darwin", Os::Mac);
        let partial = find();
        std::fs::write(format!("{directory}/.complete"), [])?;
        let without_link = find();
        std::fs::write(format!("{bin}/rcmake-lsp"), [])?;
        let with_link = find();
        std::fs::remove_dir_all(directory)?;

        assert_eq!(partial, None);
        assert_eq!(without_link, Some(Server::new(format!("{bin}/rcmake"))));
        assert_eq!(with_link, Some(Server::new(format!("{bin}/rcmake-lsp"))));
        Ok(())
    }
}
