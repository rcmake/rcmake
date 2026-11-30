//! The `APK` generator: assemble an Android application package from the staging tree.
//!
//! The generator drives the Android SDK build tools (`aapt2`, `d8`, `zipalign`,
//! `apksigner`) and the JDK, without Gradle. Every tool runs through [`Host::run`].
//! The behavior and the diagnostics follow CMake 4.5.1, whose messages name the
//! bundled `CPackAPK.cmake` and `CPackAPKMaven.cmake` modules.
//!
//! The steps run in this order:
//!
//! 1. [`sdk`]: find the Android SDK, the NDK, and the JDK.
//! 2. [`inputs`]: collect the manifest, resources, assets, archives, and sources.
//! 3. [`manifest`]: edit and merge the application manifest.
//! 4. [`build`]: compile the resources and the Java code.
//! 5. [`native`]: add the native libraries and all other files.
//! 6. [`sign`]: align and sign the package.

mod build;
mod inputs;
mod manifest;
mod maven;
mod native;
mod sdk;
mod sign;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcmake_base::list::{self, Empty};
use rcmake_base::{BString, truth};
use rcmake_diag::{
    Backtrace, DiagCategory, Diagnostic, Effect, Frame, FrameKind, Location, MessageKind,
    RenderOptions, render,
};
use rcmake_eval::Interp;
use rcmake_host::path::{from_native_cmake, to_native};
use rcmake_host::{
    CommandSpec, FileKind, Follow, Host, HostError, Input, Output, ProcessResult, ReadRange,
    RunRequest, Stream,
};

use super::installer::is_windows_host;
use crate::config::{CpackConfig, absolute};
use crate::{CpackError, PackageContext, PackageGenerator, error};

/// Interpreter variable that keeps the directory that `cpack` runs in.
const CWD_VARIABLE: &[u8] = b"_RCMAKE_CPACK_APK_CWD";
/// Largest captured output of one tool.
const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
/// Largest number of entries in one recursive directory walk.
const WALK_LIMIT: usize = 200_000;
/// Largest directory depth of one recursive directory walk.
const WALK_DEPTH: usize = 128;

/// The CPack `APK` generator.
pub(super) struct Apk;

impl PackageGenerator for Apk {
    fn name(&self) -> &'static str {
        "APK"
    }

    fn extension(&self) -> &'static str {
        ".apk"
    }

    fn prepare_config(
        &self,
        _host: &dyn Host,
        interp: &mut Interp,
        cwd: &Path,
    ) -> Result<(), CpackError> {
        let mut cx = interp.cx();
        // The staging tree is the root of the APK.
        if !cx.var_defined(b"CPACK_INCLUDE_TOPLEVEL_DIRECTORY") {
            cx.set_var(b"CPACK_INCLUDE_TOPLEVEL_DIRECTORY", "0".into());
        }
        cx.set_var(CWD_VARIABLE, from_native_cmake(cwd));
        Ok(())
    }

    fn package(&self, _: &PackageContext<'_>) -> Result<Vec<PathBuf>, CpackError> {
        Err(error("CPackAPK requires a CPack interpreter"))
    }

    fn package_with_interp(
        &self,
        cx: &PackageContext<'_>,
        _: &crate::ComponentMembers,
        interp: &mut Interp,
    ) -> Result<Vec<PathBuf>, CpackError> {
        let mut session = Session::new(cx);
        let package = session
            .path_var(b"CPACK_TEMPORARY_PACKAGE_FILE_NAME")
            .ok_or_else(|| error("CPACK_TEMPORARY_PACKAGE_FILE_NAME not specified"))?;
        // A package of an earlier run must not count as the result of this run.
        crate::stage::remove_entry(cx.host, &package)?;
        if let Err(failure) = assemble(&mut session, interp, &package) {
            let cause = match failure {
                Failure::Script(diagnostic) => {
                    cx.host.write_out(
                        Stream::Stderr,
                        &render(&diagnostic, &RenderOptions::default()),
                    );
                    String::new()
                }
                Failure::Cpack(cause) => format!("{cause}\nCPack Error: "),
            };
            return Err(failed(format!(
                "{cause}Error while executing CPackAPK.cmake"
            )));
        }
        if !session.exists(&package) {
            return Err(failed(format!(
                "APK package was not generated at '{}'",
                from_native_cmake(&package)
            )));
        }
        Ok(vec![package])
    }
}

/// An error of the generator, followed by the line that CPack adds.
fn failed(message: String) -> CpackError {
    error(format!(
        "{message}\nCPack Error: Problem compressing the directory"
    ))
}

/// Run all steps and write the package to `package`.
fn assemble(session: &mut Session<'_>, interp: &mut Interp, package: &Path) -> Result<(), Failure> {
    let sdk = sdk::find_sdk(session)?;
    let tools = sdk::find_tools(session, &sdk)?;
    let ndk = sdk::find_ndk(session, &sdk)?;
    let jdk = sdk::find_jdk(session)?;
    session.make_paths_absolute();
    let session = &*session;

    // The work directory is named after the staging tree, so that no package
    // file name can make the two the same directory.
    let work = &session.work;
    crate::stage::remove_entry(session.host, work)?;
    session.host.create_dir_all(work)?;

    let inputs = inputs::collect(session, interp)?;
    let manifest = inputs::write_manifest(session, &inputs)?;
    let apk = build::link_resources(session, &sdk, &tools, &inputs, &manifest)?;
    let jars = build::compile_java(session, &sdk, &jdk, &inputs)?;
    let dex = build::dex(session, &sdk, &tools, &jdk, &jars, &manifest)?;
    native::add_entries(session, &ndk, &jdk, &inputs, &dex, &apk)?;
    sign::align_and_sign(session, &sdk, &tools, &jdk, &apk, package)
}

/// The module whose message a [`Failure`] or a warning reports.
#[derive(Clone, Copy, Debug)]
enum Module {
    /// `CPackAPK.cmake`.
    Apk,
    /// `CPackAPKMaven.cmake`.
    Maven,
}

/// Why the package could not be assembled.
#[derive(Debug)]
enum Failure {
    /// A fatal message of one of the modules.
    Script(Box<Diagnostic>),
    /// Any other error, such as a host error.
    Cpack(CpackError),
}

impl From<CpackError> for Failure {
    fn from(value: CpackError) -> Self {
        Self::Cpack(value)
    }
}

impl From<HostError> for Failure {
    fn from(value: HostError) -> Self {
        Self::Cpack(value.into())
    }
}

/// One tool invocation.
#[derive(Clone, Debug)]
struct Tool {
    program: BString,
    args: Vec<BString>,
}

impl Tool {
    fn new(program: impl Into<BString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
        }
    }

    /// Make a tool from a CMake list: the program, then its first arguments.
    fn from_list(command: &[BString]) -> Self {
        let mut parts = command.iter().cloned();
        Self {
            program: parts.next().unwrap_or_default(),
            args: parts.collect(),
        }
    }

    fn arg(mut self, value: impl Into<BString>) -> Self {
        self.args.push(value.into());
        self
    }

    fn args<I>(mut self, values: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<BString>,
    {
        self.args.extend(values.into_iter().map(Into::into));
        self
    }

    fn path(self, value: &Path) -> Self {
        self.arg(from_native_cmake(value))
    }

    /// The command line as messages show it.
    fn text(&self) -> BString {
        let mut text = self.program.clone();
        for arg in &self.args {
            text.push(b' ');
            text.extend_from_slice(arg);
        }
        text
    }
}

/// The result and the output of one tool invocation.
struct Finished {
    result: ProcessResult,
    stdout: BString,
    stderr: BString,
}

impl Finished {
    fn success(&self) -> bool {
        self.result == ProcessResult::Exited(0)
    }

    fn result_text(&self) -> String {
        match &self.result {
            ProcessResult::Exited(code) => code.to_string(),
            ProcessResult::Signaled(signal) => format!("signal {signal}"),
            ProcessResult::TimedOut => "timeout".to_owned(),
            ProcessResult::SpawnFailed(err) => {
                let mut text = err.to_string();
                if let Some(first) = text.get_mut(..1) {
                    first.make_ascii_lowercase();
                }
                text
            }
        }
    }
}

/// The host, the configuration, and the directories of one packaging run.
struct Session<'a> {
    host: &'a dyn Host,
    cfg: CpackConfig,
    /// The directory that `cpack` runs in. Relative variable values start here.
    cwd: PathBuf,
    /// The staging tree.
    staging: PathBuf,
    /// The directory for intermediate files.
    work: PathBuf,
}

impl<'a> Session<'a> {
    fn new(cx: &PackageContext<'a>) -> Self {
        let cfg = CpackConfig {
            vars: cx.vars.clone(),
        };
        let cwd = cfg
            .get(CWD_VARIABLE)
            .map_or_else(|| cx.host.initial_cwd(), to_native);
        let mut work = cx.staging_dir.as_os_str().to_owned();
        work.push(".apkbuild");
        Self {
            host: cx.host,
            cfg,
            cwd,
            staging: cx.staging_dir.to_owned(),
            work: PathBuf::from(work),
        }
    }

    /// The value of a variable, or an empty string.
    fn var(&self, name: &[u8]) -> &[u8] {
        self.cfg.get(name).unwrap_or_default()
    }

    /// The value of a variable that `if(<name>)` accepts.
    fn truthy(&self, name: &[u8]) -> Option<&[u8]> {
        self.cfg.get(name).filter(|value| !truth::is_off(value))
    }

    fn defined(&self, name: &[u8]) -> bool {
        self.cfg.get(name).is_some()
    }

    fn list(&self, name: &[u8]) -> Vec<BString> {
        self.cfg.list(name)
    }

    fn real_path(&self, path: &Path) -> PathBuf {
        self.host
            .canonicalize(path)
            .unwrap_or_else(|_| path.to_owned())
    }

    /// The real path of `value`, as `file(REAL_PATH)` at `line` gives it.
    /// A path that does not exist warns and resolves lexically against the current directory.
    fn existing_path(&self, value: &[u8], line: u32) -> BString {
        let resolved = absolute(&self.cwd, value);
        if let Ok(path) = self.host.canonicalize(&resolved) {
            return from_native_cmake(&path);
        }
        let mut message = b"Given path:\n  ".to_vec();
        message.extend_from_slice(value);
        message.extend_from_slice(b"\ndoes not refer to an existing path on disk.");
        let mut diagnostic = self.diagnostic(
            MessageKind::AuthorWarning,
            Effect::None,
            Module::Apk,
            line,
            message,
        );
        diagnostic.category = Some(DiagCategory::Author);
        diagnostic.location = self.location(Module::Apk, line, "file");
        self.host.write_out(
            Stream::Stderr,
            &render(&diagnostic, &RenderOptions::default()),
        );
        from_native_cmake(&resolved)
    }

    /// Make the relative paths of the path variables absolute. They are relative
    /// to the directory `cpack` runs in, but the tools run in the work directory.
    fn make_paths_absolute(&mut self) {
        for name in [
            "MANIFEST",
            "RESOURCE_DIRECTORIES",
            "ASSET_DIRECTORIES",
            "JAVA_SOURCE_DIRECTORIES",
            "JARS",
            "KEYSTORE",
            "MAVEN_CACHE_DIRECTORY",
        ] {
            let name = BString::from(format!("CPACK_APK_{name}"));
            if !self.defined(&name) {
                continue;
            }
            let paths: Vec<BString> = self
                .list(&name)
                .into_iter()
                .map(|value| {
                    let path = to_native(&value);
                    if path.is_absolute() || path.has_root() {
                        value
                    } else {
                        self.existing_path(&value, 367)
                    }
                })
                .collect();
            self.cfg.vars.insert(name, list::join(paths));
        }
    }

    /// The path in a variable that `if(<name>)` accepts.
    fn path_var(&self, name: &[u8]) -> Option<PathBuf> {
        self.truthy(name).map(to_native)
    }

    /// The paths in a list variable, or `None` when it is not defined.
    fn path_list(&self, name: &[u8]) -> Option<Vec<PathBuf>> {
        self.defined(name).then(|| {
            self.list(name)
                .iter()
                .map(|value| to_native(value))
                .collect()
        })
    }

    /// A defined environment variable, with forward slashes.
    fn env_path(&self, name: &str) -> Option<BString> {
        let mut value = self.host.env_get(name.as_bytes())?;
        if is_windows_host(self.host) {
            for byte in value.iter_mut().filter(|byte| **byte == b'\\') {
                *byte = b'/';
            }
        }
        Some(value)
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.host
            .metadata(path, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.host
            .metadata(path, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    }

    fn exists(&self, path: &Path) -> bool {
        self.host.metadata(path, Follow::Yes).is_ok()
    }

    fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, Failure> {
        self.host
            .read(path, ReadRange::All { limit })
            .map_err(|err| {
                Failure::Cpack(error(format!(
                    "CPack APK: Cannot read '{}': {err}",
                    from_native_cmake(path)
                )))
            })
    }

    /// Replace the file `to` with a copy of `from`.
    fn copy_file(&self, from: &Path, to: &Path) -> Result<(), Failure> {
        if let Some(parent) = to.parent() {
            self.host.create_dir_all(parent)?;
        }
        crate::stage::clear_output_file(self.host, to)?;
        self.host
            .copy_file(from, to, rcmake_host::CopyOptions::default())
            .map_err(|err| {
                Failure::Cpack(error(format!(
                    "CPack APK: Cannot copy '{}' to '{}': {err}",
                    from_native_cmake(from),
                    from_native_cmake(to)
                )))
            })
    }

    /// The call of `command` at `line` of a module.
    fn location(&self, module: Module, line: u32, command: &str) -> Location {
        let name = match module {
            Module::Apk => "Modules/Internal/CPack/CPackAPK.cmake",
            Module::Maven => "Modules/Internal/CPack/CPackAPKMaven.cmake",
        };
        let file = absolute(&self.cwd, self.var(b"CMAKE_ROOT")).join(name);
        let frame = Frame {
            file: Arc::from(from_native_cmake(&file).as_slice()),
            line,
            name: Some(Arc::from(command.as_bytes())),
            kind: FrameKind::Command,
        };
        Location::Backtrace(Backtrace::default().push(frame))
    }

    fn diagnostic(
        &self,
        kind: MessageKind,
        effect: Effect,
        module: Module,
        line: u32,
        message: impl Into<BString>,
    ) -> Diagnostic {
        Diagnostic {
            kind,
            effect,
            category: None,
            policy: None,
            location: self.location(module, line, "message"),
            body: message.into(),
            annotations: None,
        }
    }

    /// A fatal message of `CPackAPK.cmake` at `line`.
    fn fail(&self, line: u32, message: impl Into<BString>) -> Failure {
        self.fail_in(Module::Apk, line, message)
    }

    fn fail_in(&self, module: Module, line: u32, message: impl Into<BString>) -> Failure {
        Failure::Script(Box::new(self.diagnostic(
            MessageKind::Error,
            Effect::Fatal,
            module,
            line,
            message,
        )))
    }

    /// A warning of `CPackAPK.cmake` at `line`.
    fn warn(&self, line: u32, message: impl Into<BString>) {
        let diagnostic = self.diagnostic(
            MessageKind::Warning,
            Effect::None,
            Module::Apk,
            line,
            message,
        );
        self.host.write_out(
            Stream::Stderr,
            &render(&diagnostic, &RenderOptions::default()),
        );
    }

    /// A `message(STATUS)` line.
    fn status(&self, message: impl std::fmt::Display) {
        self.host
            .write_out(Stream::Stdout, format!("-- {message}\n").as_bytes());
    }

    /// A line that shows only with `CPACK_APK_DEBUG`.
    fn debug(&self, message: impl std::fmt::Display) {
        if self.truthy(b"CPACK_APK_DEBUG").is_some() {
            // The module passes the text on as a list, which drops each `;`.
            let message = message.to_string().replace(';', "");
            self.host.write_out(
                Stream::Stderr,
                format!("CPackAPK:Debug: {message}\n").as_bytes(),
            );
        }
    }

    /// The environment of this process with the `changes` applied.
    fn environment(&self, changes: &[(&str, &[u8])]) -> Vec<(BString, BString)> {
        let windows = is_windows_host(self.host);
        let mut env = self.host.env_all();
        for (name, value) in changes {
            env.retain(|(key, _)| {
                if windows {
                    !key.as_slice().eq_ignore_ascii_case(name.as_bytes())
                } else {
                    key.as_slice() != name.as_bytes()
                }
            });
            env.push(((*name).into(), (*value).into()));
        }
        env
    }

    /// Run a tool and capture its output. A tool that fails is not an error here.
    fn execute(
        &self,
        tool: &Tool,
        cwd: &Path,
        env: Vec<(BString, BString)>,
        merged: bool,
    ) -> Result<Finished, Failure> {
        let output = self.host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: tool.program.clone(),
                    args: tool.args.clone(),
                }],
                cwd: cwd.to_owned(),
                env,
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: if merged {
                    Output::SharedWithStdout
                } else {
                    Output::Capture
                },
                timeout: None,
                tee: false,
                default_error_mode: false,
            },
            OUTPUT_LIMIT,
        )?;
        let result = output
            .results
            .into_iter()
            .next()
            .ok_or_else(|| Failure::Cpack(error(format!("No result from {}", tool.program))))?;
        Ok(Finished {
            result,
            stdout: output.stdout.into(),
            stderr: output.stderr.into(),
        })
    }

    /// Run a tool in the work directory and require success.
    fn run(
        &self,
        description: &str,
        tool: &Tool,
        changes: &[(&str, &[u8])],
    ) -> Result<(), Failure> {
        let command = tool.text();
        self.debug(format_args!("Running {description}: {command}"));
        let finished = self.execute(tool, &self.work, self.environment(changes), false)?;
        let (stdout, stderr) = (&finished.stdout, &finished.stderr);
        if !finished.success() {
            return Err(self.fail(
                32,
                format!(
                    "CPack APK: {description} failed with exit code {}.\nCommand: {command}\n{stdout}{stderr}",
                    finished.result_text()
                ),
            ));
        }
        if !stdout.is_empty() || !stderr.is_empty() {
            self.debug(format_args!("Output of {description}: {stdout}{stderr}"));
        }
        Ok(())
    }

    /// The names in `dir`, sorted, each with `true` for a directory.
    /// A directory that cannot be read has no names.
    fn children(&self, dir: &Path) -> Vec<(BString, bool)> {
        let Ok(entries) = self.host.read_dir(dir) else {
            return Vec::new();
        };
        let mut children: Vec<(BString, bool)> = entries
            .into_iter()
            .filter(|entry| !entry.name.starts_with(b"._"))
            .map(|entry| {
                let path = dir.join(to_native(&entry.name));
                let is_dir = self.is_dir(&path);
                (entry.name, is_dir)
            })
            .collect();
        children.sort();
        children
    }

    /// All entries below `root` as sorted relative paths with `/`, each with
    /// `true` for a directory. Links to directories are not followed.
    fn walk(&self, root: &Path) -> Result<Vec<(BString, bool)>, Failure> {
        let mut found = Vec::new();
        let mut pending = vec![(root.to_owned(), BString::default(), 0_usize)];
        while let Some((dir, prefix, depth)) = pending.pop() {
            if !self.is_dir(&dir) {
                continue;
            }
            for entry in self.host.read_dir(&dir)? {
                if entry.name.starts_with(b"._") {
                    continue;
                }
                let path = dir.join(to_native(&entry.name));
                let mut relative = prefix.clone();
                relative.extend_from_slice(&entry.name);
                let is_dir = self
                    .host
                    .metadata(&path, Follow::No)
                    .is_ok_and(|meta| meta.kind == FileKind::Dir);
                found.push((relative.clone(), is_dir));
                if found.len() > WALK_LIMIT || depth >= WALK_DEPTH {
                    return Err(Failure::Cpack(error(format!(
                        "CPack APK: Too many files below '{}'",
                        from_native_cmake(root)
                    ))));
                }
                if is_dir {
                    relative.push(b'/');
                    pending.push((path, relative, depth + 1));
                }
            }
        }
        found.sort();
        Ok(found)
    }

    /// All files below `root` as sorted relative paths with `/`.
    fn files(&self, root: &Path) -> Result<Vec<BString>, Failure> {
        Ok(self
            .walk(root)?
            .into_iter()
            .filter_map(|(path, is_dir)| (!is_dir).then_some(path))
            .collect())
    }

    /// Split a value as a CMake list.
    fn split(value: &[u8]) -> Vec<BString> {
        list::split(value, Empty::Drop)
    }
}
