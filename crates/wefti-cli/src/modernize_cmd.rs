// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti modernize` lossless CMake rewrite command (ADR-070).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wefti_api::Freshness;
use wefti_base::{BString, hash::HashAlgo};
use wefti_buildinfo::{
    BuildSnapshot, CacheSet, DiffOptions, PackageObservation, QUERY_FILES, TraceCall, TraceInput,
    compare, load, render_text,
};
use wefti_host::{
    FileKind, Follow, Host, HostResult, Output, RunOutput, RunRequest, Stream, WriteMode,
    WriteScope, path,
};
use wefti_json::Value;
use wefti_language_tools::config::ConfigCache;
use wefti_language_tools::discovery::{
    DiscoveryLimits, FileStamp, MAX_DISCOVERY_DEPTH, ProjectRootCache, discover_files_with_config,
    resolve_operand, write_atomic_checked,
};
use wefti_language_tools::lint::LintLimits;
use wefti_language_tools::modernize::{
    ALL_RULES, ModernizeFinding, ModernizeOptions, RewriteClass, apply_plan, plan_file,
    render_unified_diff,
};

const HELP: &str = "\
Usage: wefti modernize [<path>...] [--diff] [--apply] [--allow-behavior-change]
                       [--rule <id>]... [--no-verify] [-G <gen>] [-B <dir>]
                       [--json] [-h|--help]

Report proposed CMake rewrites. With --diff, show the proposed patch.
Use --apply to write the edits after verification in a staged source tree.
The command checks that both configurations evaluated each edited file.
Use --allow-behavior-change to also apply rules that can change the configuration.
Use --no-verify to skip the configure comparison. Syntax checks still run.
Use -G to select the generator and -B to select the temporary directory parent.
Repeat --rule to limit the rewrites.
";

const MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Options {
    paths: Vec<PathBuf>,
    rewrite: ModernizeOptions,
    apply: bool,
    diff: bool,
    json: bool,
    no_verify: bool,
    generator: Option<BString>,
    build_parent: Option<PathBuf>,
    help: bool,
}

fn parse(args: &[BString]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|value| !value.is_empty() && !value.starts_with(b"-"))
                .ok_or_else(|| format!("Supply a value for {arg}."))
        };
        match arg.as_slice() {
            b"-h" | b"--help" => {
                options.help = true;
                break;
            }
            b"--" => {
                options.paths.extend(args.map(|arg| path::to_native(arg)));
                break;
            }
            b"--diff" => options.diff = true,
            b"--apply" => options.apply = true,
            b"--json" => options.json = true,
            b"--allow-behavior-change" => options.rewrite.allow_behavior_change = true,
            b"--no-verify" => options.no_verify = true,
            b"--rule" => {
                let id = value()?;
                let selected = ALL_RULES
                    .iter()
                    .find(|rule| id.as_slice() == rule.id.as_bytes())
                    .ok_or_else(|| format!("Unknown modernization rule {id:?}."))?;
                options.rewrite.selected_rules.push(selected.id.to_owned());
            }
            b"-G" => options.generator = Some(value()?.clone()),
            b"-B" => options.build_parent = Some(path::to_native(value()?)),
            _ if arg.starts_with(b"-") => return Err(format!("Unknown option {arg:?}.")),
            _ => options.paths.push(path::to_native(arg)),
        }
    }
    Ok(options)
}

/// Report or apply selected modernization rules.
pub(crate) fn run(argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let error = |code, message: &str| {
        host.write_out(
            Stream::Stderr,
            format!("wefti modernize: {message}\n").as_bytes(),
        );
        code
    };
    let options = match parse(args) {
        Ok(options) => options,
        Err(message) => return error(2, &message),
    };
    if options.help {
        host.write_out(Stream::Stdout, HELP.as_bytes());
        return 0;
    }
    match execute(argv0, &options, &host) {
        Ok(rejected) => i32::from(rejected),
        Err(message) => error(1, &message),
    }
}

#[derive(Clone)]
struct Source {
    path: PathBuf,
    stamp: FileStamp,
    bytes: Vec<u8>,
}

impl Source {
    fn read(host: &dyn Host, path: PathBuf, limit: usize) -> Result<Self, String> {
        let stat = || {
            host.metadata_fresh(&path, Follow::No)
                .map_err(|error| error.to_string())
        };
        let meta = stat()?;
        if meta.kind != FileKind::File {
            return Err(format!("{} must be a regular file.", path.display()));
        }
        let stamp = FileStamp::from_metadata(&meta);
        let bytes = host
            .read_regular(&path, limit as u64)
            .map_err(|error| error.to_string())?;
        if !stamp.matches_identity(&FileStamp::from_metadata(&stat()?)) {
            return Err(format!("{} changed while Wefti read it.", path.display()));
        }
        Ok(Self { path, stamp, bytes })
    }

    fn plan(&self, options: &ModernizeOptions) -> Result<(Vec<ModernizeFinding>, Vec<u8>), String> {
        let plan = plan_file(&self.bytes, &self.path, options);
        let output = apply_plan(&self.bytes, &plan)
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
        Ok((plan.findings, output))
    }
}

#[derive(Default)]
struct Report {
    findings: Vec<(PathBuf, ModernizeFinding)>,
    proofs: Vec<ProofResult>,
    patch: String,
}

struct ProofResult {
    root: PathBuf,
    rules: String,
    status: &'static str,
    detail: String,
}

impl Report {
    fn emit(&self, host: &dyn Host, options: &Options) {
        if options.json {
            let report = Value::object_from([
                (
                    "findings",
                    Value::array_from(self.findings.iter().map(|(file, finding)| {
                        Value::object_from([
                            ("path", Value::string(path::from_native_cmake(file))),
                            ("line", Value::UInt(u64::from(finding.line))),
                            ("rule", Value::string(finding.rule.id)),
                            ("class", Value::string(class_name(finding.rule.class))),
                            ("eligible", Value::Bool(finding.applies)),
                        ])
                    })),
                ),
                (
                    "proofs",
                    Value::array_from(self.proofs.iter().map(|proof| {
                        Value::object_from([
                            (
                                "project",
                                Value::string(path::from_native_cmake(&proof.root)),
                            ),
                            ("rules", Value::string(proof.rules.as_str())),
                            ("status", Value::string(proof.status)),
                            ("detail", Value::string(proof.detail.as_str())),
                        ])
                    })),
                ),
                ("diff", Value::string(self.patch.as_str())),
            ]);
            let mut output = wefti_json::write_compact(&report);
            output.push(b'\n');
            host.write_out(Stream::Stdout, &output);
            return;
        }
        if options.diff {
            host.write_out(Stream::Stdout, self.patch.as_bytes());
        } else if self.findings.is_empty() {
            host.write_out(Stream::Stdout, b"No modernization rules matched.\n");
        } else {
            let mut text = String::new();
            for class in [RewriteClass::Equivalent, RewriteClass::BehaviorChange] {
                let mut findings = self
                    .findings
                    .iter()
                    .filter(|(_, finding)| finding.rule.class == class)
                    .peekable();
                if findings.peek().is_some() {
                    let _ = writeln!(text, "{}", class_name(class));
                }
                for (file, finding) in findings {
                    let gated = if finding.applies {
                        ""
                    } else {
                        " Requires --allow-behavior-change."
                    };
                    let _ = writeln!(
                        text,
                        "{}:{} [{}] {}{gated}",
                        file.display(),
                        finding.line,
                        finding.rule.id,
                        finding.rule.description
                    );
                }
            }
            host.write_out(Stream::Stdout, text.as_bytes());
        }
        for proof in &self.proofs {
            let stream = if options.diff || proof.status == "rejected" {
                Stream::Stderr
            } else {
                Stream::Stdout
            };
            host.write_out(
                stream,
                format!(
                    "{} [{}] {}\n",
                    proof.root.display(),
                    proof.rules,
                    proof.detail.trim_end()
                )
                .as_bytes(),
            );
        }
    }
}

fn class_name(class: RewriteClass) -> &'static str {
    match class {
        RewriteClass::Equivalent => "Equivalent",
        RewriteClass::BehaviorChange => "BehaviorChange",
    }
}

fn execute(
    argv0: Option<&BString>,
    options: &Options,
    host: &Arc<dyn Host>,
) -> Result<bool, String> {
    let cwd = host.initial_cwd();
    let paths = discover_files_with_config(
        host.as_ref(),
        &cwd,
        &options.paths,
        &DiscoveryLimits::default(),
        &mut ConfigCache::default(),
        &mut ProjectRootCache::default(),
    )
    .map_err(|error| format!("{}: {}", error.path.display(), error.message))?;
    let mut report = Report::default();
    let mut files_by_project = BTreeMap::<Option<PathBuf>, Vec<Source>>::new();
    let limits = LintLimits::default();
    let mut remaining = MAX_TOTAL_BYTES;
    for path in paths {
        let path = if options.apply {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(format!("Invalid listfile path {}.", path.display()));
            };
            host.canonicalize_fresh(parent)
                .map_err(|error| error.to_string())?
                .join(name)
        } else {
            path
        };
        let source = Source::read(host.as_ref(), path, limits.max_input_bytes.min(remaining))?;
        remaining -= source.bytes.len();
        let (findings, output) = source.plan(&options.rewrite)?;
        let label = source.path.strip_prefix(&cwd).unwrap_or(&source.path);
        report.findings.extend(
            findings
                .into_iter()
                .map(|finding| (label.to_owned(), finding)),
        );
        if source.bytes == output {
            continue;
        }
        if options.apply {
            let project = if options.no_verify {
                None
            } else {
                Some(project_root(host.as_ref(), &source.path, &cwd)?.ok_or_else(|| {
                    format!("No enclosing CMake project can verify {}. Use --no-verify to apply the edit without configure verification.", source.path.display())
                })?)
            };
            files_by_project.entry(project).or_default().push(source);
        } else if options.diff {
            report
                .patch
                .push_str(&render_unified_diff(label, &source.bytes, &output));
        }
    }

    let mut rejected = false;
    for (project, mut files) in files_by_project {
        let original = options.diff.then(|| {
            files
                .iter()
                .map(|file| file.bytes.clone())
                .collect::<Vec<_>>()
        });
        if let Some(root) = project {
            rejected |= prove_project(argv0, options, host, &root, &mut files, &mut report)?;
        } else {
            let edits = propose(&files, &options.rewrite)?;
            publish_edits(host.as_ref(), &mut files, &edits)?;
        }
        if let Some(original) = original {
            for (file, old) in files.iter().zip(original) {
                let label = file.path.strip_prefix(&cwd).unwrap_or(&file.path);
                report
                    .patch
                    .push_str(&render_unified_diff(label, &old, &file.bytes));
            }
        }
    }
    report.emit(host.as_ref(), options);
    Ok(rejected)
}

fn project_root(host: &dyn Host, file: &Path, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let mut project = None;
    for dir in file.ancestors().skip(1).take(MAX_DISCOVERY_DEPTH) {
        match host.entry_kind(&dir.join("CMakeLists.txt"), Follow::Yes) {
            Ok(FileKind::File) => project = Some(dir.to_path_buf()),
            Ok(_) => {
                return Err(format!(
                    "{} is not a regular file.",
                    dir.join("CMakeLists.txt").display()
                ));
            }
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        if (dir == cwd && project.is_some())
            || host.entry_kind(&dir.join(".git"), Follow::No).is_ok()
        {
            break;
        }
    }
    project
        .map(|dir| host.canonicalize(&dir).map_err(|error| error.to_string()))
        .transpose()
}

fn propose(files: &[Source], options: &ModernizeOptions) -> Result<Vec<Option<Vec<u8>>>, String> {
    files
        .iter()
        .map(|source| {
            let (_, output) = source.plan(options)?;
            Ok((output != source.bytes).then_some(output))
        })
        .collect()
}

fn publish_edits(
    host: &dyn Host,
    files: &mut [Source],
    edits: &[Option<Vec<u8>>],
) -> Result<(), String> {
    let mut written = 0;
    let outcome = (|| {
        for (source, edit) in files.iter().zip(edits) {
            if let Some(bytes) = edit {
                write_atomic_checked(host, &source.path, &source.stamp, bytes)?;
            }
            written += 1;
        }
        let updated = files
            .iter()
            .zip(edits)
            .map(|(source, edit)| {
                edit.as_ref()
                    .map(|bytes| read_candidate(host, &source.path, bytes))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (source, updated) in files.iter_mut().zip(updated) {
            if let Some(updated) = updated {
                *source = updated;
            }
        }
        Ok(())
    })();
    if outcome.is_err() {
        let mut failures = Vec::new();
        for (source, edit) in files.iter_mut().zip(edits).take(written).rev() {
            let Some(bytes) = edit else { continue };
            let restored = (|| {
                let current = read_candidate(host, &source.path, bytes)?;
                write_atomic_checked(host, &source.path, &current.stamp, &source.bytes)?;
                source.stamp = read_candidate(host, &source.path, &source.bytes)?.stamp;
                Ok::<_, String>(())
            })();
            if let Err(error) = restored {
                failures.push(error);
            }
        }
        if !failures.is_empty() {
            return Err(format!(
                "Cannot restore every listfile. {}",
                failures.join("\n")
            ));
        }
    }
    outcome
}

fn read_candidate(host: &dyn Host, path: &Path, bytes: &[u8]) -> Result<Source, String> {
    let current = Source::read(
        host,
        path.to_path_buf(),
        LintLimits::default().max_input_bytes,
    )?;
    if current.bytes != bytes {
        return Err(format!("{} changed during modernization.", path.display()));
    }
    Ok(current)
}

struct TempBuilds<'a> {
    host: &'a dyn Host,
    root: PathBuf,
    created_parents: Vec<PathBuf>,
}

impl<'a> TempBuilds<'a> {
    fn new(host: &'a dyn Host, parent: Option<&Path>) -> Result<Self, String> {
        let cwd = host.initial_cwd();
        let parent = parent
            .map(|dir| resolve_operand(&cwd, dir))
            .unwrap_or_else(|| {
                [b"TMPDIR".as_slice(), b"TEMP", b"TMP"]
                    .iter()
                    .find_map(|key| {
                        let dir = path::to_native(&host.env_get(key)?);
                        (dir.is_absolute()
                            && host.entry_kind(&dir, Follow::Yes) == Ok(FileKind::Dir))
                        .then_some(dir)
                    })
                    .unwrap_or_else(|| {
                        let tmp = PathBuf::from("/tmp");
                        if !cfg!(windows) && host.entry_kind(&tmp, Follow::Yes) == Ok(FileKind::Dir)
                        {
                            tmp
                        } else {
                            cwd
                        }
                    })
            });
        let mut temp = Self {
            host,
            root: PathBuf::new(),
            created_parents: Vec::new(),
        };
        let parent = temp.prepare_parent(&parent)?;
        let pid = host.system().pid;
        for _ in 0..32 {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let root = parent.join(format!(".wefti-modernize.{pid}.{sequence}"));
            match host.create_private_dir(&root) {
                Ok(()) => {
                    temp.root = root;
                    return Ok(temp);
                }
                Err(error) if error.kind == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("Cannot create a temporary directory for configure verification.".into())
    }

    fn prepare_parent(&mut self, target: &Path) -> Result<PathBuf, String> {
        let mut missing = Vec::new();
        for dir in target.ancestors().take(MAX_DISCOVERY_DEPTH) {
            match self.host.entry_kind(dir, Follow::Yes) {
                Ok(FileKind::Dir) => {
                    let mut parent = self
                        .host
                        .canonicalize(dir)
                        .map_err(|error| error.to_string())?;
                    for name in missing.into_iter().rev() {
                        parent.push(name);
                        self.host
                            .create_private_dir(&parent)
                            .map_err(|error| error.to_string())?;
                        self.created_parents.push(parent.clone());
                    }
                    return Ok(parent);
                }
                Ok(_) => return Err(format!("{} must be a directory.", dir.display())),
                Err(error) if error.kind == ErrorKind::NotFound => {
                    if let Some(name) = dir.file_name() {
                        missing.push(name);
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err(format!(
            "Cannot resolve {} as a temporary build directory.",
            target.display()
        ))
    }

    fn stage(&self, source: &Path, target: &Path) -> Result<(), String> {
        let mut tree = SourceCopy {
            host: self.host,
            excluded: &self.root,
            created_parents: &self.created_parents,
            bytes_left: 512 << 20,
            entries_left: DiscoveryLimits::default().max_visited_entries,
        };
        tree.copy(source, target, 0)
    }

    fn proof(
        &self,
        argv0: Option<&BString>,
        host: &Arc<dyn Host>,
        slot: &str,
        generator: Option<&BString>,
        original: &Path,
        files: &[Source],
    ) -> Result<BuildSnapshot, String> {
        let stage_parent = self.root.join("source");
        self.host
            .create_private_dir(&stage_parent)
            .map_err(|error| error.to_string())?;
        let staged = stage_parent.join(original.file_name().unwrap_or_default());
        self.stage(&self.root.join("seed"), &staged)?;
        let checked = files
            .iter()
            .map(|file| {
                let relative = file
                    .path
                    .strip_prefix(original)
                    .map_err(|_| format!("{} is outside the project.", file.path.display()))?;
                let target = staged.join(relative);
                let staged_file = Source::read(
                    self.host,
                    target.clone(),
                    LintLimits::default().max_input_bytes,
                )?;
                if staged_file.bytes != file.bytes {
                    write_atomic_checked(self.host, &target, &staged_file.stamp, &file.bytes)?;
                }
                Ok((file, path::from_native_cmake(&target)))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let build = self.root.join(slot);
        let result = self.configure(argv0, host, &staged, &build, generator).and_then(|snapshot| {
            let receipt = crate::configure::receipt::read(
                self.host, &build.join(crate::configure::receipt::RECEIPT),
            );
            let digests = receipt.as_ref().and_then(|receipt| receipt.get("listfileDigests"));
            for (file, staged_path) in checked {
                let expected = HashAlgo::Sha256.hex_digest(&file.bytes);
                if !digests.and_then(|digests| digests.get(staged_path))
                    .and_then(Value::as_str).is_some_and(|digest| digest == expected)
                {
                    return Err(format!(
                        "The configure of {} did not evaluate the expected bytes of {}. Use --no-verify to apply this edit without configure verification.",
                        original.display(), file.path.display(),
                    ));
                }
            }
            Ok(snapshot)
        });
        for dir in [&stage_parent, &build] {
            self.host
                .remove_dir_all(dir)
                .map_err(|error| error.to_string())?;
        }
        result
    }

    fn configure(
        &self,
        argv0: Option<&BString>,
        host: &Arc<dyn Host>,
        source: &Path,
        build: &Path,
        generator: Option<&BString>,
    ) -> Result<BuildSnapshot, String> {
        let query = build.join(".cmake/api/v1/query");
        self.host
            .create_dir_all(&query)
            .map_err(|error| error.to_string())?;
        for file in QUERY_FILES {
            self.host
                .write(&query.join(file), b"", WriteMode::CreateNew)
                .map_err(|error| error.to_string())?;
        }
        let mut args = vec![
            argv0.cloned().unwrap_or_else(|| "wefti".into()),
            "-S".into(),
            path::from_native_cmake(source),
            "-B".into(),
            path::from_native_cmake(build),
        ];
        if let Some(generator) = generator {
            args.extend(["-G".into(), generator.clone()]);
        }
        let configure_host = Arc::new(ProofHost {
            base: Arc::clone(host),
            cwd: source.to_path_buf(),
            env: Mutex::new(host.env_all().into_iter().collect()),
        });
        configure_host.env_set(b"PWD", Some(&path::from_native(source)));
        let code = crate::run(&args, Arc::clone(&configure_host) as Arc<dyn Host>);
        if code != 0 {
            return Err(format!(
                "Configure failed in {} with exit code {code}.",
                source.display()
            ));
        }
        let trace = trace_input(configure_host.as_ref(), build);
        load(configure_host.as_ref(), build, trace).map_err(|error| error.to_string())
    }
}

struct SourceCopy<'a> {
    host: &'a dyn Host,
    excluded: &'a Path,
    created_parents: &'a [PathBuf],
    bytes_left: u64,
    entries_left: usize,
}

impl SourceCopy<'_> {
    fn copy(&mut self, source: &Path, target: &Path, depth: usize) -> Result<(), String> {
        if depth >= MAX_DISCOVERY_DEPTH
            || self
                .host
                .canonicalize_fresh(source)
                .map_err(|error| error.to_string())?
                != source
        {
            return Err(format!(
                "Cannot stage directory {} safely.",
                source.display()
            ));
        }
        self.host
            .create_private_dir(target)
            .map_err(|error| error.to_string())?;
        let (entries, truncated) = self
            .host
            .read_dir_bounded(source, self.entries_left)
            .map_err(|error| error.to_string())?;
        if truncated {
            return Err("The project exceeds the staging entry limit. Use --no-verify to apply without configure verification.".into());
        }
        self.entries_left -= entries.len();
        for entry in entries {
            if entry.name.starts_with(b"._") {
                continue;
            }
            let name = path::to_native(&entry.name);
            let input = source.join(&name);
            let output = target.join(name);
            if input == self.excluded || self.created_parents.contains(&input) {
                continue;
            }
            match entry.kind {
                FileKind::Dir => self.copy(&input, &output, depth + 1)?,
                FileKind::File => {
                    let meta = self
                        .host
                        .metadata_fresh(&input, Follow::No)
                        .map_err(|error| error.to_string())?;
                    let data = self
                        .host
                        .read_regular(&input, self.bytes_left)
                        .map_err(|error| format!("Cannot stage {}. {error}", input.display()))?;
                    self.bytes_left -= data.len() as u64;
                    self.host
                        .write(&output, &data, WriteMode::CreateNew)
                        .map_err(|error| error.to_string())?;
                    if !cfg!(windows) && meta.mode & 0o777 != 0 {
                        self.host
                            .set_permissions(&output, meta.mode & 0o777)
                            .map_err(|error| error.to_string())?;
                    }
                }
                _ => {
                    return Err(format!(
                        "Cannot stage {}. Verification requires regular files and directories. Use --no-verify to apply without configure verification.",
                        input.display(),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Drop for TempBuilds<'_> {
    fn drop(&mut self) {
        if !self.root.as_os_str().is_empty()
            && let Err(error) = self.host.remove_dir_all(&self.root)
        {
            self.host.write_out(
                Stream::Stderr,
                format!(
                    "wefti modernize: Cannot remove {}. {error}\n",
                    self.root.display()
                )
                .as_bytes(),
            );
        }
        for dir in self.created_parents.iter().rev() {
            let _ = self.host.remove_dir(dir);
        }
    }
}

fn prove_project(
    argv0: Option<&BString>,
    options: &Options,
    host: &Arc<dyn Host>,
    root: &Path,
    files: &mut [Source],
    report: &mut Report,
) -> Result<bool, String> {
    let temp = TempBuilds::new(host.as_ref(), options.build_parent.as_deref())?;
    temp.stage(root, &temp.root.join("seed"))?;
    let configure = |slot, files: &[Source]| {
        temp.proof(argv0, host, slot, options.generator.as_ref(), root, files)
    };
    let mut before = configure("before", files)?;
    let mut planned = files.to_vec();
    let diff_options = DiffOptions {
        cache: CacheSet::All,
        ..DiffOptions::default()
    };
    let selected = |id: &str| {
        options.rewrite.selected_rules.is_empty()
            || options
                .rewrite
                .selected_rules
                .iter()
                .any(|selected| selected == id)
    };
    let mut rejected = false;
    let equivalent = ALL_RULES
        .iter()
        .filter(|rule| rule.class == RewriteClass::Equivalent && selected(rule.id))
        .map(|rule| vec![rule.id.to_owned()]);
    let behavior = options
        .rewrite
        .allow_behavior_change
        .then(|| {
            ALL_RULES
                .iter()
                .filter(|rule| rule.class == RewriteClass::BehaviorChange && selected(rule.id))
                .map(|rule| rule.id.to_owned())
                .collect::<Vec<_>>()
        })
        .filter(|ids| !ids.is_empty());

    for (ids, allow_changes) in equivalent
        .map(|ids| (ids, false))
        .chain(behavior.map(|ids| (ids, true)))
    {
        let rules = ids.join(", ");
        let edits = propose(
            &planned,
            &ModernizeOptions {
                allow_behavior_change: allow_changes,
                selected_rules: ids,
            },
        )?;
        if edits.iter().all(Option::is_none) {
            continue;
        }
        let mut candidate = planned.clone();
        for (file, edit) in candidate.iter_mut().zip(edits) {
            if let Some(bytes) = edit {
                file.bytes = bytes;
            }
        }
        let (status, detail) = match configure("after", &candidate) {
            Ok(after) => {
                let diff = compare(&before, &after, &diff_options);
                if allow_changes || diff.exit_code() == 0 {
                    let detail = if allow_changes {
                        render_text(&before, &after, &diff, false)
                    } else {
                        "Applied. No configuration differences.".into()
                    };
                    planned = candidate;
                    before = after;
                    (if allow_changes { "applied" } else { "verified" }, detail)
                } else {
                    rejected = true;
                    (
                        "rejected",
                        format!(
                            "Rejected rule edits.\n{}",
                            render_text(&before, &after, &diff, false),
                        ),
                    )
                }
            }
            Err(message) => {
                rejected = true;
                ("rejected", format!("Rejected rule edits.\n{message}"))
            }
        };
        report.proofs.push(ProofResult {
            root: root.to_path_buf(),
            rules,
            status,
            detail,
        });
    }
    let edits = files
        .iter()
        .zip(planned)
        .map(|(original, planned)| (original.bytes != planned.bytes).then_some(planned.bytes))
        .collect::<Vec<_>>();
    publish_edits(host.as_ref(), files, &edits)?;
    Ok(rejected)
}

fn trace_input(host: &dyn Host, build: &Path) -> TraceInput {
    let Some(saved) = crate::configure::find_hints::load_saved(host, build) else {
        return TraceInput::Missing;
    };
    match saved.freshness {
        Freshness::Past(reason) => TraceInput::Past(reason.into()),
        Freshness::Current => TraceInput::Current {
            complete: saved.document.completed && saved.document.store.all_calls_kept(),
            calls: saved
                .document
                .store
                .calls
                .into_iter()
                .map(|call| TraceCall {
                    name: call.name,
                    observation: PackageObservation {
                        package_call: call.package_call,
                        outcome: call.outcome.label().into(),
                        version: call.version,
                        selected: call.selected.map(|selected| selected.file),
                    },
                })
                .collect(),
        },
    }
}

// Each configure starts with the same environment and sends its log to stderr.
struct ProofHost {
    base: Arc<dyn Host>,
    cwd: PathBuf,
    env: Mutex<BTreeMap<BString, BString>>,
}

impl Host for ProofHost {
    wefti_host::forward_host!(base, fs);
    wefti_host::forward_host!(@ base, supports_process_execution);
    wefti_host::forward_host!(@ base, open_jobserver);
    wefti_host::forward_host!(@method base, run_windows_raw_bounded(
        req: &RunRequest, raw_args: &[u8], limit: usize) -> HostResult<RunOutput>);
    wefti_host::forward_host!(@method base, registry_host_view() -> Option<wefti_host::RegistryView>);
    wefti_host::forward_host!(@method base, registry_value(root: wefti_host::RegistryRoot,
        subkey: &[u8], name: Option<&[u8]>, view: wefti_host::RegistryView) -> wefti_host::HostResult<Option<BString>>);
    wefti_host::forward_host!(@method base, registry_value_with_separator(root: wefti_host::RegistryRoot,
        subkey: &[u8], name: Option<&[u8]>, view: wefti_host::RegistryView, separator: Option<&[u8]>) -> wefti_host::HostResult<Option<BString>>);
    wefti_host::forward_host!(@method base, registry_subkeys(root: wefti_host::RegistryRoot,
        subkey: &[u8], view: wefti_host::RegistryView) -> wefti_host::HostResult<Option<Vec<BString>>>);
    wefti_host::forward_host!(@method base, registry_value_names(root: wefti_host::RegistryRoot,
        subkey: &[u8], view: wefti_host::RegistryView) -> wefti_host::HostResult<Option<Vec<BString>>>);
    wefti_host::forward_host!(@method base, read_stdin(limit: u64) -> wefti_host::HostResult<Vec<u8>>);
    wefti_host::forward_host!(@method base, is_terminal(stream: Stream) -> bool);
    wefti_host::forward_host!(@method base, terminal_width(stream: Stream) -> Option<usize>);
    wefti_host::forward_host!(@method base, now() -> wefti_host::FileTime);
    wefti_host::forward_host!(@method base, now_for_cache() -> wefti_host::FileTime);
    wefti_host::forward_host!(@method base, note_clock_content());
    wefti_host::forward_host!(@method base, format_now(format: &[u8], utc: bool) -> Option<BString>);
    wefti_host::forward_host!(@method base, monotonic() -> std::time::Duration);
    wefti_host::forward_host!(@method base, sleep(duration: std::time::Duration));
    wefti_host::forward_host!(@method base, time_zone() -> wefti_host::TimeZone);
    wefti_host::forward_host!(@method base, current_exe() -> wefti_host::HostResult<PathBuf>);
    fn initial_cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    wefti_host::forward_host!(@method base, system() -> wefti_host::SystemInfo);
    wefti_host::forward_host!(@method base, effective_uid() -> Option<u32>);

    fn run(
        &self,
        request: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.run_bounded_streaming(request, 16 * 1024 * 1024, on_output)
    }

    fn run_bounded_streaming(
        &self,
        request: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let redirect_stdout = request.stdout == Output::Inherit;
        let request = proof_request(request);
        self.base
            .run_bounded_streaming(&request, limit, &mut |stream, bytes| {
                if stream == Stream::Stdout && redirect_stdout {
                    self.base.write_out(Stream::Stderr, bytes);
                } else {
                    on_output(stream, bytes);
                }
            })
    }

    fn run_bounded_confined_streaming(
        &self,
        request: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let redirect_stdout = request.stdout == Output::Inherit;
        let request = proof_request(request);
        self.base
            .run_bounded_confined_streaming(&request, limit, scope, &mut |stream, bytes| {
                if stream == Stream::Stdout && redirect_stdout {
                    self.base.write_out(Stream::Stderr, bytes);
                } else {
                    on_output(stream, bytes);
                }
            })
    }

    fn run_bounded(&self, request: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        self.run_bounded_streaming(request, limit, &mut |_, _| {})
    }

    fn run_confined(
        &self,
        request: &RunRequest,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.run_bounded_confined_streaming(request, 16 * 1024 * 1024, scope, on_output)
    }

    fn run_bounded_confined(
        &self,
        request: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        self.run_bounded_confined_streaming(request, limit, scope, &mut |_, _| {})
    }

    fn env_get(&self, key: &[u8]) -> Option<BString> {
        let env = self.env.lock().ok()?;
        if cfg!(windows) {
            env.get(key.to_ascii_uppercase().as_slice()).cloned()
        } else {
            env.get(key).cloned()
        }
    }

    fn env_set(&self, key: &[u8], value: Option<&[u8]>) {
        if let Ok(mut env) = self.env.lock() {
            let key = if cfg!(windows) {
                key.to_ascii_uppercase().into()
            } else {
                BString::from(key)
            };
            if let Some(value) = value {
                env.insert(key, value.into());
            } else {
                env.remove(&key);
            }
        }
    }

    fn env_all(&self) -> Vec<(BString, BString)> {
        self.env
            .lock()
            .map(|env| {
                env.iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_out(&self, _stream: Stream, bytes: &[u8]) {
        self.base.write_out(Stream::Stderr, bytes);
    }
}

fn proof_request(request: &RunRequest) -> RunRequest {
    let mut request = request.clone();
    let limit = Duration::from_secs(120);
    request.timeout = Some(request.timeout.map_or(limit, |timeout| timeout.min(limit)));
    if request.stdout == Output::Inherit {
        request.stdout = Output::Stream;
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::{HostResult, PureHost};

    fn fixture() -> Arc<PureHost> {
        let work = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        Arc::new(PureHost::new(work.to_path_buf(), work.join("wefti")))
    }

    fn invoke(host: &Arc<PureHost>, args: &[&str]) -> i32 {
        run(
            None,
            &args.iter().copied().map(BString::from).collect::<Vec<_>>(),
            Arc::clone(host) as Arc<dyn Host>,
        )
    }

    #[test]
    fn diff_reports_equivalent_edits_without_writing() -> HostResult<()> {
        let host = fixture();
        let source = host.initial_cwd().join("CMakeLists.txt");
        let original = b"exec_program(tool ARGS arg)\nadd_definitions(-DNAME)\nfile(GLOB SOURCES *.c)\nadd_library(app ${SOURCES})\ntarget_link_libraries(app dep)\n";
        host.seed_file(&source, original)?;
        assert_eq!(invoke(&host, &["--diff"]), 0);
        let out = host.stream_bytes(Stream::Stdout).to_string();
        assert!(
            out.contains("--- a/CMakeLists.txt\n+++ b/CMakeLists.txt"),
            "{out}"
        );
        assert!(out.contains("+execute_process(COMMAND tool arg)"), "{out}");
        assert!(out.contains("+add_compile_definitions(NAME)"), "{out}");
        assert!(
            out.contains("+file(GLOB SOURCES CONFIGURE_DEPENDS *.c)"),
            "{out}"
        );
        assert!(!out.contains("+target_link_libraries"), "{out}");
        assert_eq!(host.read_regular(&source, 4096)?, original);
        Ok(())
    }

    #[test]
    fn summary_groups_classes_and_json_reports_gated_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        for json in [false, true] {
            let host = fixture();
            host.seed_file(
                &host.initial_cwd().join("CMakeLists.txt"),
                b"add_definitions(-DNAME)\ntarget_link_libraries(app dep)\n",
            )?;
            assert_eq!(invoke(&host, if json { &["--json"] } else { &[] }), 0);
            let out = host.stream_bytes(Stream::Stdout);
            if json {
                let value = wefti_json::parse(&out, &wefti_json::ReadOptions::default())?;
                let findings = value
                    .get("findings")
                    .and_then(Value::as_array)
                    .ok_or("Missing findings.")?;
                let [_, gated] = findings else {
                    return Err("Expected two findings.".into());
                };
                assert_eq!(
                    gated.get("class").and_then(Value::as_str),
                    Some("BehaviorChange")
                );
                assert_eq!(gated.get("eligible"), Some(&Value::Bool(false)));
            } else {
                let out = out.to_string();
                assert!(out.contains("Equivalent\n"));
                assert!(out.contains("BehaviorChange\n"));
                assert!(out.contains("Requires --allow-behavior-change."));
            }
        }
        Ok(())
    }

    #[test]
    fn apply_respects_rules_and_behavior_gate_in_standalone_module() -> HostResult<()> {
        let host = fixture();
        let module = host.initial_cwd().join("setup.cmake");
        host.seed_file(
            &module,
            b"add_definitions(-DNAME)\ntarget_link_libraries(app dep)\n",
        )?;
        assert_eq!(
            invoke(&host, &["--apply", "--rule", "tll-keyword", "setup.cmake"]),
            0
        );
        assert_eq!(
            host.read_regular(&module, 4096)?,
            b"add_definitions(-DNAME)\ntarget_link_libraries(app dep)\n"
        );
        let args = [
            "--apply",
            "--rule",
            "tll-keyword",
            "--allow-behavior-change",
            "setup.cmake",
        ];
        assert_eq!(invoke(&host, &args), 1);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .to_string()
                .contains("Use --no-verify")
        );
        assert_eq!(
            host.read_regular(&module, 4096)?,
            b"add_definitions(-DNAME)\ntarget_link_libraries(app dep)\n"
        );
        assert_eq!(
            invoke(
                &host,
                &[
                    "--no-verify",
                    "--apply",
                    "--rule",
                    "tll-keyword",
                    "--allow-behavior-change",
                    "setup.cmake"
                ]
            ),
            0
        );
        assert_eq!(
            host.read_regular(&module, 4096)?,
            b"add_definitions(-DNAME)\ntarget_link_libraries(app PRIVATE dep)\n"
        );
        Ok(())
    }

    #[test]
    fn publish_restores_earlier_files_if_a_later_file_changed()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = fixture();
        let first = host.initial_cwd().join("first.cmake");
        let second = host.initial_cwd().join("second.cmake");
        let original = b"add_definitions(-DA)\n";
        host.seed_file(&first, original)?;
        host.seed_file(&second, original)?;
        let mut files = [
            Source::read(host.as_ref(), first.clone(), 4096)?,
            Source::read(host.as_ref(), second.clone(), 4096)?,
        ];
        let edits = propose(&files, &ModernizeOptions::default())?;
        host.seed_file(&second, b"# New user content.\n")?;
        assert!(publish_edits(host.as_ref(), &mut files, &edits).is_err());
        assert_eq!(host.read_regular(&first, 4096)?, original);
        assert_eq!(host.read_regular(&second, 4096)?, b"# New user content.\n");
        Ok(())
    }

    #[test]
    fn usage_errors_leave_the_file_unchanged() -> HostResult<()> {
        let host = fixture();
        let file = host.initial_cwd().join("CMakeLists.txt");
        let original = b"add_definitions(-DA)\n";
        host.seed_file(&file, original)?;
        for args in [
            &["--rule", "missing", "--apply"][..],
            &["--rule"],
            &["-G"],
            &["-B"],
        ] {
            assert_eq!(invoke(&host, args), 2);
        }
        assert_eq!(invoke(&host, &["--help"]), 0);
        assert_eq!(host.read_regular(&file, 4096)?, original);
        Ok(())
    }
}
