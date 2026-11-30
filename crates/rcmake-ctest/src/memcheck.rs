//! Memory checking for `ctest -T MemCheck` and `ctest_memcheck()`.
//!
//! The session wraps each test command in the memory checker, reads the
//! checker output after each test, counts the defects, and writes
//! `DynamicAnalysis.xml`. The checker types and the parsing rules follow
//! CTest in CMake 4.5.1: Valgrind, Purify, Dr. Memory, BoundsChecker, the
//! CUDA sanitizer (`compute-sanitizer` or `cuda-memcheck`), and the five
//! compiler sanitizers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rcmake_base::BString;
use rcmake_host::{CommandSpec, FileKind, Follow, Host, ReadRange, RunRequest, Stream, path};
use rcmake_regex::{MatchOptions, Regex};

use crate::CtestError;
use crate::cli::Invocation;
use crate::dart::{Configuration, Dashboard};
use crate::execution::{ResultLine, Status};
use crate::junit::{escape, write_file};
use crate::selection::PlannedTest;

/// The configuration keys that select and configure the memory checker.
pub(crate) const CONFIGURATION_KEYS: &[&[u8]] = &[
    b"MemoryCheckType",
    b"MemoryCheckCommand",
    b"MemoryCheckCommandOptions",
    b"MemoryCheckSanitizerOptions",
    b"MemoryCheckSuppressionFile",
    b"PurifyCommand",
    b"ValgrindCommand",
    b"ValgrindCommandOptions",
    b"DrMemoryCommand",
    b"DrMemoryCommandOptions",
    b"BoundsCheckerCommand",
    b"CudaSanitizerCommand",
    b"CudaSanitizerCommandOptions",
];

/// The line that separates the test output from the BoundsChecker XML.
const BOUNDS_CHECKER_MARKER: &str = "******######*****Begin BOUNDS CHECKER XML******######******";

/// Largest memory checker output file that CTest reads.
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

/// Step budget for one regular expression search on one line.
const REGEX_STEPS: u64 = 1_000_000;

/// The short and long names of the fixed defect types, in CTest order.
const FIXED_DEFECTS: [(&str, &str); 22] = [
    ("ABR", "Threading Problem"),
    ("ABW", "ABW"),
    ("ABWL", "ABWL"),
    ("COR", "COR"),
    ("EXU", "EXU"),
    ("FFM", "FFM"),
    ("FIM", "FIM"),
    ("FMM", "Mismatched deallocation"),
    ("FMR", "FMR"),
    ("FMW", "FMW"),
    ("FUM", "FUM"),
    ("IPR", "IPR"),
    ("IPW", "IPW"),
    ("MAF", "MAF"),
    ("MLK", "Memory Leak"),
    ("MPK", "Potential Memory Leak"),
    ("NPR", "NPR"),
    ("ODS", "ODS"),
    ("PAR", "Invalid syscall param"),
    ("PLK", "PLK"),
    ("UMC", "Uninitialized Memory Conditional"),
    ("UMR", "Uninitialized Memory Read"),
];

const ABR: usize = 0;
const ABW: usize = 1;
const FIM: usize = 6;
const FMM: usize = 7;
const FMR: usize = 8;
const FMW: usize = 9;
const IPW: usize = 12;
const MLK: usize = 14;
const MPK: usize = 15;
const PAR: usize = 18;
const UMC: usize = 20;
const UMR: usize = 21;

/// Returns `true` if the invocation runs the memory check step.
pub(crate) fn requested(invocation: &Invocation) -> bool {
    invocation.actions.iter().any(|action| action == "memcheck")
}

/// The kind of memory checker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    Valgrind,
    Purify,
    DrMemory,
    BoundsChecker,
    CudaSanitizer,
    Address,
    Leak,
    Thread,
    Memory,
    UndefinedBehavior,
}

impl Style {
    fn checker_name(self) -> &'static str {
        match self {
            Self::Valgrind => "Valgrind",
            Self::Purify => "Purify",
            Self::DrMemory => "DrMemory",
            Self::BoundsChecker => "BoundsChecker",
            Self::CudaSanitizer => "CudaSanitizer",
            Self::Address => "AddressSanitizer",
            Self::Leak => "LeakSanitizer",
            Self::Thread => "ThreadSanitizer",
            Self::Memory => "MemorySanitizer",
            Self::UndefinedBehavior => "UndefinedBehaviorSanitizer",
        }
    }

    fn sanitizer(name: &[u8]) -> Option<Self> {
        match name {
            b"AddressSanitizer" => Some(Self::Address),
            b"LeakSanitizer" => Some(Self::Leak),
            b"ThreadSanitizer" => Some(Self::Thread),
            b"MemorySanitizer" => Some(Self::Memory),
            b"UndefinedBehaviorSanitizer" => Some(Self::UndefinedBehavior),
            _ => None,
        }
    }

    fn is_sanitizer(self) -> bool {
        matches!(
            self,
            Self::Address | Self::Leak | Self::Thread | Self::Memory | Self::UndefinedBehavior
        )
    }

    /// Returns `true` for the checkers that use the fixed defect types.
    fn fixed_defects(self) -> bool {
        matches!(
            self,
            Self::Valgrind | Self::Purify | Self::DrMemory | Self::BoundsChecker
        )
    }
}

/// The custom commands and the ignore list of the memory check step.
#[derive(Clone, Debug, Default)]
pub(crate) struct Custom {
    /// `CTEST_CUSTOM_PRE_MEMCHECK`: the command text and the split command.
    pub(crate) pre: Vec<(BString, CommandSpec)>,
    /// `CTEST_CUSTOM_POST_MEMCHECK`: the command text and the split command.
    pub(crate) post: Vec<(BString, CommandSpec)>,
    /// `CTEST_CUSTOM_MEMCHECK_IGNORE`: the names of the tests to leave out.
    pub(crate) ignore: Vec<BString>,
}

/// The checker arguments on the verbose `Memory check command:` line.
///
/// CTest quotes each checker option on this line. A sanitizer puts its
/// options in one environment argument, such as `ASAN_OPTIONS=...`, and CTest
/// writes that argument without quotes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Announcement {
    /// The number of quoted checker arguments before the test command.
    pub(crate) quoted: usize,
    /// `true` when one unquoted environment argument follows the quoted
    /// arguments.
    pub(crate) environment: bool,
}

/// The memory checker command and its options.
#[derive(Clone, Debug)]
pub(crate) struct Checker {
    style: Style,
    tester: BString,
    dynamic: Vec<BString>,
    options: Vec<BString>,
    environment: Option<BString>,
    output: BString,
    log_with_pid: bool,
}

/// A memory checker that cannot start. The message is an error when
/// `error` is `true`, and a warning otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SetupError {
    pub(crate) message: String,
    pub(crate) error: bool,
}

impl Checker {
    /// Selects and configures the memory checker for the build tree `dir`.
    ///
    /// # Errors
    ///
    /// Returns the CTest message when no checker is set, the checker type is
    /// unknown, or the suppression file does not exist.
    pub(crate) fn new(
        host: &dyn Host,
        dir: &Path,
        configuration: &Configuration,
        cmake: &BString,
    ) -> Result<Self, SetupError> {
        let setting = |key: &[u8]| configuration.memory_check_value(key);
        let exists = |file: &[u8]| {
            !file.is_empty() && host.metadata(&path::to_native(file), Follow::Yes).is_ok()
        };
        let kind = setting(b"MemoryCheckType");
        let mut style = None;
        let mut tester = BString::default();
        let command = setting(b"MemoryCheckCommand");
        if exists(&command) {
            tester.clone_from(&command);
            let name = file_name(&command);
            let contains = |needle: &[u8]| name.windows(needle.len()).any(|part| part == needle);
            style = if contains(b"valgrind") || kind == "Valgrind" {
                Some(Style::Valgrind)
            } else if contains(b"drmemory") || kind == "DrMemory" {
                Some(Style::DrMemory)
            } else if contains(b"purify") {
                Some(Style::Purify)
            } else if contains(b"BC") {
                Some(Style::BoundsChecker)
            } else if contains(b"cuda-memcheck") || contains(b"compute-sanitizer") {
                Some(Style::CudaSanitizer)
            } else {
                None
            };
        } else {
            for (key, candidate) in [
                (b"PurifyCommand".as_slice(), Style::Purify),
                (b"ValgrindCommand", Style::Valgrind),
                (b"DrMemoryCommand", Style::DrMemory),
                (b"BoundsCheckerCommand", Style::BoundsChecker),
                (b"CudaSanitizerCommand", Style::CudaSanitizer),
            ] {
                let command = setting(key);
                if exists(&command) {
                    tester = command;
                    style = Some(candidate);
                    break;
                }
            }
        }
        if let Some(sanitizer) = Style::sanitizer(&kind) {
            tester.clone_from(cmake);
            style = Some(sanitizer);
        }
        if style.is_none() {
            style = match kind.as_slice() {
                b"Purify" => Some(Style::Purify),
                b"BoundsChecker" => Some(Style::BoundsChecker),
                b"Valgrind" => Some(Style::Valgrind),
                b"DrMemory" => Some(Style::DrMemory),
                b"CudaSanitizer" => Some(Style::CudaSanitizer),
                _ => None,
            };
        }
        if tester.is_empty() {
            return Err(SetupError {
                message:
                    "Memory checker (MemoryCheckCommand) not set, or cannot find the specified program."
                        .into(),
                error: false,
            });
        }
        let Some(style) = style else {
            return Err(SetupError {
                message: format!("Do not understand memory checker: {tester}"),
                error: true,
            });
        };
        let option_text = [
            b"MemoryCheckCommandOptions".as_slice(),
            b"ValgrindCommandOptions",
            b"DrMemoryCommandOptions",
            b"CudaSanitizerCommandOptions",
        ]
        .into_iter()
        .map(setting)
        .find(|value| !value.is_empty())
        .unwrap_or_default();
        let mut options = parse_arguments(&option_text);
        let build = path::from_native_cmake(dir);
        let output: BString = format!("{build}/Testing/Temporary/MemoryChecker.??.log").into();
        let suppressions = setting(b"MemoryCheckSuppressionFile");
        let missing_suppressions = || SetupError {
            message: format!("Cannot find memory checker suppression file: {suppressions}"),
            error: true,
        };
        let mut checker = Self {
            style,
            tester,
            dynamic: Vec::new(),
            options: Vec::new(),
            environment: None,
            output,
            log_with_pid: style.is_sanitizer(),
        };
        match style {
            Style::Valgrind => {
                if options.is_empty() {
                    options = [
                        "-q",
                        "--tool=memcheck",
                        "--leak-check=yes",
                        "--show-reachable=yes",
                        "--num-callers=50",
                    ]
                    .map(BString::from)
                    .to_vec();
                }
                if !suppressions.is_empty() {
                    if !exists(&suppressions) {
                        return Err(missing_suppressions());
                    }
                    options.push(prefixed(b"--suppressions=", &suppressions));
                }
                checker
                    .dynamic
                    .push(prefixed(b"--log-file=", &checker.output));
            }
            Style::DrMemory => {
                let temporary = format!("{build}/Testing/Temporary/DrMemory");
                for flag in ["-quiet", "-batch"] {
                    if !options.iter().any(|option| option == flag) {
                        options.push(flag.into());
                    }
                }
                checker.dynamic.push("-logdir".into());
                match options.iter().position(|option| option == "-logdir") {
                    Some(index) if index + 1 < options.len() => {
                        let directory: Vec<_> = options.drain(index..index + 2).collect();
                        let directory = directory.get(1).cloned().unwrap_or_default();
                        checker.output = prefixed(&directory, b"/*/results.txt");
                        checker.dynamic.push(directory);
                    }
                    _ => {
                        let directory = format!("{temporary}/??");
                        checker.output = format!("{directory}/*/results.txt").into();
                        checker.dynamic.push(directory.into());
                    }
                }
                if !options.iter().any(|option| option == "-symcache_dir") {
                    checker.dynamic.push("-symcache_dir".into());
                    checker.dynamic.push(format!("{temporary}/cache").into());
                }
                if !suppressions.is_empty() {
                    if !exists(&suppressions) {
                        return Err(missing_suppressions());
                    }
                    options.push("-suppress".into());
                    options.push(suppressions.clone());
                }
                options.push("--".into());
            }
            Style::Purify => {
                let flag: &[u8] = if host.system().sysname.starts_with(b"Windows") {
                    if !suppressions.is_empty() {
                        if !exists(&suppressions) {
                            return Err(missing_suppressions());
                        }
                        options.push(prefixed(b"/FilterFiles=", &suppressions));
                    }
                    b"/SAVETEXTDATA="
                } else {
                    b"-log-file="
                };
                checker.dynamic.push(prefixed(flag, &checker.output));
            }
            Style::BoundsChecker => {
                checker.dynamic = vec![
                    "/B".into(),
                    format!("{build}/Testing/Temporary/MemoryChecker.??.DPbd").into(),
                    "/X".into(),
                    checker.output.clone(),
                ];
                options.push("/M".into());
            }
            Style::CudaSanitizer => {
                if options.is_empty() {
                    options = ["--tool", "memcheck", "--leak-check", "full"]
                        .map(BString::from)
                        .to_vec();
                }
                checker.dynamic = vec!["--log-file".into(), checker.output.clone()];
            }
            Style::Address
            | Style::Leak
            | Style::Thread
            | Style::Memory
            | Style::UndefinedBehavior => {
                checker.dynamic = vec!["-E".into(), "env".into()];
                let variable = match style {
                    Style::Address => "ASAN_OPTIONS",
                    Style::Leak => "LSAN_OPTIONS",
                    Style::Thread => "TSAN_OPTIONS",
                    Style::Memory => "MSAN_OPTIONS",
                    _ => "UBSAN_OPTIONS",
                };
                let mut value = format!("{variable}=log_path='{}'", checker.output);
                if !suppressions.is_empty() {
                    let _ = write!(value, ":suppressions={suppressions}");
                }
                let extra = setting(b"MemoryCheckSanitizerOptions");
                if !extra.is_empty() {
                    let _ = write!(value, ":{extra}");
                }
                checker.environment = Some(value.into());
            }
        }
        checker.options = options;
        Ok(checker)
    }

    /// Returns the command that runs `command` for test `index` in the checker.
    pub(crate) fn wrap(&self, host: &dyn Host, command: &CommandSpec, index: usize) -> CommandSpec {
        let index = index.to_string();
        let mut args = Vec::new();
        let mut next_is_directory = false;
        for option in &self.dynamic {
            let option = replace_index(option, &index);
            if next_is_directory {
                next_is_directory = false;
                let _ = host.create_dir_all(&path::to_native(&option));
            }
            if self.style == Style::DrMemory && (option == "-logdir" || option == "-symcache_dir") {
                next_is_directory = true;
            }
            args.push(option);
        }
        match &self.environment {
            Some(variable) => {
                let mut variable = variable.clone();
                for option in &self.options {
                    variable.push(b' ');
                    variable.extend_from_slice(option);
                }
                args.push(replace_index(&variable, &index));
            }
            None => args.extend(self.options.iter().cloned()),
        }
        args.push(command.program.clone());
        args.extend(command.args.iter().cloned());
        CommandSpec {
            program: self.tester.clone(),
            args,
        }
    }

    /// Returns the checker arguments that [`Checker::wrap`] puts before the
    /// test command, in the form of the `Memory check command:` line.
    fn announcement(&self) -> Announcement {
        match self.environment {
            Some(_) => Announcement {
                quoted: self.dynamic.len(),
                environment: true,
            },
            None => Announcement {
                quoted: self.dynamic.len() + self.options.len(),
                environment: false,
            },
        }
    }

    /// Returns the output file of test `index`, without the process ID suffix.
    fn output_file(&self, index: usize) -> BString {
        replace_index(&self.output, &index.to_string())
    }
}

/// Returns `value` with the first `??` replaced by `index`.
fn replace_index(value: &[u8], index: &str) -> BString {
    match value.windows(2).position(|pair| pair == b"??") {
        Some(position) => {
            let (before, after) = value.split_at(position);
            [before, index.as_bytes(), after.get(2..).unwrap_or_default()]
                .concat()
                .into()
        }
        None => value.into(),
    }
}

fn prefixed(prefix: &[u8], value: &[u8]) -> BString {
    [prefix, value].concat().into()
}

/// Returns the file name of a path in CMake form or native form.
fn file_name(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .rposition(|&byte| byte == b'/' || (cfg!(windows) && byte == b'\\'))
        .map_or(0, |position| position + 1);
    value.get(start..).unwrap_or_default()
}

/// Splits a command line into arguments, as `cmSystemTools::ParseArguments`
/// does: spaces separate arguments, and double quotes group text.
pub(crate) fn parse_arguments(text: &[u8]) -> Vec<BString> {
    let mut arguments = Vec::new();
    let mut current = Vec::new();
    let mut quoted = false;
    let mut started = false;
    for &byte in text {
        match byte {
            b'"' => {
                quoted = !quoted;
                started = true;
            }
            b' ' | b'\t' | b'\n' | b'\r' if !quoted => {
                if started {
                    arguments.push(BString::from(std::mem::take(&mut current)));
                    started = false;
                }
            }
            _ => {
                current.push(byte);
                started = true;
            }
        }
    }
    if started {
        arguments.push(current.into());
    }
    arguments
}

/// One finished test, as the memory check step records it.
struct Record {
    number: usize,
    name: BString,
    directory: PathBuf,
    status: Status,
    command: String,
    labels: Vec<BString>,
    output: Vec<u8>,
}

/// The defect types that the checker reports, with their counts.
#[derive(Default)]
struct Defects {
    names: Vec<(String, String)>,
}

impl Defects {
    fn new(style: Style) -> Self {
        let names = if style.fixed_defects() {
            FIXED_DEFECTS
                .iter()
                .map(|&(short, long)| (short.to_owned(), long.to_owned()))
                .collect()
        } else {
            Vec::new()
        };
        Self { names }
    }

    /// Returns the index of a defect type, and adds the type when it is new.
    fn find_or_add(&mut self, name: &str) -> usize {
        if let Some(index) = self.names.iter().position(|(short, _)| short == name) {
            return index;
        }
        self.names.push((name.to_owned(), name.to_owned()));
        self.names.len() - 1
    }

    fn short(&self, index: usize) -> &str {
        self.names.get(index).map_or("", |(short, _)| short)
    }
}

/// The result of reading one test output.
struct Analysis {
    log: String,
    counts: Vec<u64>,
    defects: u64,
}

impl Analysis {
    fn add(&mut self, index: usize) {
        if self.counts.len() <= index {
            self.counts.resize(index + 1, 0);
        }
        if let Some(count) = self.counts.get_mut(index) {
            *count += 1;
        }
        self.defects += 1;
    }
}

/// The memory check state of one test run.
pub(crate) struct Session {
    checker: Checker,
    dir: PathBuf,
    quiet: bool,
    records: Vec<Record>,
    errors: Vec<String>,
}

/// The totals of a memory check run.
pub(crate) struct Summary {
    /// The number of defects in all tests.
    pub(crate) defect_count: u64,
    /// Whether any memory checker error occurred during startup or analysis.
    pub(crate) has_errors: bool,
}

impl Session {
    /// Starts a memory check session when the invocation runs the memory check step.
    ///
    /// # Errors
    ///
    /// Returns [`CtestError::Memcheck`] when the memory checker cannot start.
    pub(crate) fn start(
        host: &dyn Host,
        dir: &Path,
        invocation: &Invocation,
        configuration: &Configuration,
        quiet: bool,
    ) -> Result<Option<Self>, CtestError> {
        if !requested(invocation) {
            return Ok(None);
        }
        let cmake = path::from_native(&crate::script::cmake_executable(host));
        let checker = Checker::new(host, dir, configuration, &cmake).map_err(|error| {
            CtestError::Memcheck {
                message: error.message,
                error: error.error,
            }
        })?;
        Ok(Some(Self {
            checker,
            dir: dir.to_path_buf(),
            quiet,
            records: Vec::new(),
            errors: Vec::new(),
        }))
    }

    /// Wraps the command of `request` in the memory checker for test `index`.
    pub(crate) fn apply(&self, host: &dyn Host, request: &mut RunRequest, index: usize) {
        if let Some(command) = request.pipeline.first_mut() {
            *command = self.checker.wrap(host, command, index);
        }
    }

    /// Returns the checker arguments that CTest prints on the
    /// `Memory check command:` line before each test, or `None` when the
    /// memory check step is quiet.
    pub(crate) fn announcement(&self) -> Option<Announcement> {
        (!self.quiet).then(|| self.checker.announcement())
    }

    /// Appends the checker output of a finished test to its output and records the test.
    pub(crate) fn finish_test(
        &mut self,
        host: &dyn Host,
        test: &PlannedTest,
        request: Option<&RunRequest>,
        result: &mut ResultLine,
    ) {
        if request.is_some() {
            self.append_output(host, test.number, &mut result.output);
        }
        let command = request
            .and_then(|request| request.pipeline.first())
            .map_or_else(String::new, |command| {
                std::iter::once(command.program.to_string())
                    .chain(command.args.iter().map(ToString::to_string))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        self.records.push(Record {
            number: test.number,
            name: test.name.clone(),
            directory: test.directory.clone(),
            status: result.status,
            command,
            labels: test.list(b"LABELS"),
            output: result.output.clone(),
        });
    }

    fn warn(&self, host: &dyn Host, message: &str) {
        host.write_out(Stream::Stderr, format!("{message}\n").as_bytes());
    }

    fn error(&mut self, host: &dyn Host, message: &str) {
        self.errors.push(message.to_owned());
        host.write_out(Stream::Stderr, format!("{message}\n").as_bytes());
    }

    /// Reads the checker output files of test `index` into `output`.
    fn append_output(&mut self, host: &dyn Host, index: usize, output: &mut Vec<u8>) {
        match self.checker.style {
            Style::BoundsChecker => {
                let Some(file) = self.output_files(host, index).into_iter().next() else {
                    return;
                };
                match host.read(
                    &path::to_native(&file),
                    ReadRange::All {
                        limit: MAX_LOG_BYTES,
                    },
                ) {
                    Ok(content) => {
                        output.extend_from_slice(BOUNDS_CHECKER_MARKER.as_bytes());
                        output.push(b'\n');
                        for line in lines(&content) {
                            output.extend_from_slice(line);
                            output.push(b'\n');
                        }
                    }
                    Err(_) => {
                        self.error(
                            host,
                            &format!("Cannot read memory tester output file: {file}"),
                        );
                    }
                }
            }
            Style::DrMemory => {
                let base = self
                    .checker
                    .output
                    .strip_suffix(b"/*/results.txt".as_slice())
                    .unwrap_or(&self.checker.output);
                let directory = replace_index(base, &index.to_string());
                for file in glob(host, &directory, b"resfile.") {
                    match host.read(
                        &path::to_native(&file),
                        ReadRange::All {
                            limit: MAX_LOG_BYTES,
                        },
                    ) {
                        Ok(content) => {
                            let location = lines(&content).next().unwrap_or_default().to_vec();
                            self.append_file(host, &location, output);
                            let _ = host.remove_file(&path::to_native(&file));
                        }
                        Err(_) => {
                            self.error(
                                host,
                                &format!("Cannot read memory tester output file: {file}"),
                            );
                            return;
                        }
                    }
                }
            }
            _ => {
                for file in self.output_files(host, index) {
                    self.append_file(host, &file, output);
                }
            }
        }
    }

    /// Returns the output files of test `index`, and warns when none exists.
    fn output_files(&self, host: &dyn Host, index: usize) -> Vec<BString> {
        let file = self.checker.output_file(index);
        if self.checker.log_with_pid {
            let (directory, name) = split_file(&file);
            let mut prefix = name.to_vec();
            prefix.push(b'.');
            let files = glob(host, directory, &prefix);
            if files.is_empty() {
                self.warn(
                    host,
                    &format!("Cannot find memory tester output file: {file}.*"),
                );
            }
            return files;
        }
        if host.metadata(&path::to_native(&file), Follow::Yes).is_err() {
            self.warn(
                host,
                &format!("Cannot find memory tester output file: {file}"),
            );
            return Vec::new();
        }
        vec![file]
    }

    /// Appends the lines of `file` to `output`, and removes the process ID
    /// suffix from the name of a sanitizer log.
    fn append_file(&mut self, host: &dyn Host, file: &[u8], output: &mut Vec<u8>) {
        if file.is_empty() {
            return;
        }
        let native = path::to_native(file);
        let Ok(content) = host.read(
            &native,
            ReadRange::All {
                limit: MAX_LOG_BYTES,
            },
        ) else {
            self.error(
                host,
                &format!(
                    "Cannot read memory tester output file: {}",
                    BString::from(file)
                ),
            );
            return;
        };
        for line in lines(&content) {
            output.extend_from_slice(line);
            output.push(b'\n');
        }
        if self.checker.log_with_pid
            && let Some(position) = file.iter().rposition(|&byte| byte == b'.')
            && let Some(without_pid) = file.get(..position)
        {
            let _ = host.rename(&native, &path::to_native(without_pid));
        }
    }

    /// Counts the defects, prints the memory check summary, and writes
    /// `DynamicAnalysis.xml` when `dashboard` is set.
    ///
    /// # Errors
    ///
    /// Returns an error when `DynamicAnalysis.xml` cannot be written.
    pub(crate) fn finish(
        mut self,
        host: &dyn Host,
        dashboard: Option<&Dashboard>,
        times: &Times,
        name_width: usize,
    ) -> Result<Summary, CtestError> {
        let mut defects = Defects::new(self.checker.style);
        let mut totals: Vec<u64> = Vec::new();
        let mut defect_count = 0;
        let mut text = String::new();
        let mut xml = String::new();
        let base =
            dashboard.map_or_else(|| self.dir.clone(), |dashboard| dashboard.directory.clone());
        let short_path = |directory: &Path| short_path(&base, directory);
        let _ = writeln!(xml, "\t\t<TestList>");
        for record in &self.records {
            let full = format!("{}/{}", short_path(&record.directory), record.name);
            let _ = writeln!(xml, "\t\t\t<Test>{}</Test>", escape(full.as_bytes(), false));
        }
        let _ = writeln!(xml, "\t\t</TestList>");
        text.push_str("-- Processing memory checking output:\n");
        let total = self.records.len();
        let records = std::mem::take(&mut self.records);
        for (position, record) in records.iter().enumerate() {
            let analysis = self.analyze(host, &record.output, &mut defects);
            defect_count += analysis.defects;
            if analysis.defects == 0 && record.status == Status::Passed {
                continue;
            }
            let status = match record.status {
                Status::Passed => "passed",
                Status::NotRun | Status::Disabled | Status::Skipped => "notrun",
                Status::Failed | Status::Timeout => "failed",
            };
            let directory = short_path(&record.directory);
            let _ = writeln!(xml, "\t\t<Test Status=\"{status}\">");
            let _ = writeln!(xml, "\t\t\t<Name>{}</Name>", escape(&record.name, false));
            let _ = writeln!(
                xml,
                "\t\t\t<Path>{}</Path>",
                escape(directory.as_bytes(), false)
            );
            let _ = writeln!(
                xml,
                "\t\t\t<FullName>{}</FullName>",
                escape(format!("{directory}/{}", record.name).as_bytes(), false)
            );
            let _ = writeln!(
                xml,
                "\t\t\t<FullCommandLine>{}</FullCommandLine>",
                escape(record.command.as_bytes(), false)
            );
            xml.push_str("\t\t\t<Results>\n");
            let mut errors = 0;
            for (index, &count) in analysis.counts.iter().enumerate() {
                if count > 0 {
                    let long = defects
                        .names
                        .get(index)
                        .map_or("", |(_, long)| long.as_str());
                    let _ = writeln!(
                        xml,
                        "\t\t\t\t<Defect type=\"{}\">{count}</Defect>",
                        escape(long.as_bytes(), true)
                    );
                    errors += count;
                }
                if totals.len() <= index {
                    totals.resize(index + 1, 0);
                }
                if let Some(total) = totals.get_mut(index) {
                    *total += count;
                }
            }
            xml.push_str("\t\t\t</Results>\n");
            if errors > 0 {
                let mut name = format!("{} ", record.name);
                let width = name_width.max(record.name.len()) + 4;
                while name.len() < width {
                    name.push('.');
                }
                let _ = writeln!(
                    text,
                    "{}/{total} MemCheck: #{}: {name}   Defects: {errors}",
                    position + 1,
                    record.number
                );
            }
            let _ = writeln!(
                xml,
                "\t\t\t<Log>{}</Log>",
                escape(analysis.log.as_bytes(), false)
            );
            if !record.labels.is_empty() {
                xml.push_str("\t\t\t<Labels>\n");
                for label in &record.labels {
                    let _ = writeln!(xml, "\t\t\t\t<Label>{}</Label>", escape(label, false));
                }
                xml.push_str("\t\t\t</Labels>\n");
            }
            xml.push_str("\t\t</Test>\n");
        }
        text.push_str("MemCheck log files can be found here: (<#> corresponds to test number)\n");
        let output = self.checker.output.to_string().replacen("??", "<#>", 1);
        let _ = writeln!(text, "{output}");
        text.push_str("Memory checking results:\n");
        xml.push_str("\t\t<DefectList>\n");
        for (index, &count) in totals.iter().enumerate() {
            if count > 0 {
                let long = defects
                    .names
                    .get(index)
                    .map_or("", |(_, long)| long.as_str());
                let _ = writeln!(text, "{long} - {count}");
                let _ = writeln!(
                    xml,
                    "\t\t\t<Defect Type=\"{}\"/>",
                    escape(long.as_bytes(), true)
                );
            }
        }
        xml.push_str("\t\t</DefectList>\n");
        if !self.quiet {
            host.write_out(Stream::Stdout, text.as_bytes());
        }
        if let Some(dashboard) = dashboard {
            let mut document = crate::dart::site_header(host, dashboard);
            let _ = writeln!(
                document,
                "\t<DynamicAnalysis Checker=\"{}\">",
                self.checker.style.checker_name()
            );
            crate::dart::date_elements(host, &mut document, "Start", times.started);
            document.push_str(&xml);
            crate::dart::date_elements(host, &mut document, "End", times.ended);
            let _ = writeln!(
                document,
                "\t\t<ElapsedMinutes>{}</ElapsedMinutes>",
                times.elapsed.as_secs() / 60
            );
            document.push_str("\t</DynamicAnalysis>\n</Site>\n");
            let file = dashboard
                .directory
                .join("Testing")
                .join(dashboard.tag.stamp())
                .join("DynamicAnalysis.xml");
            write_file(host, &file, document.as_bytes()).map_err(|source| CtestError::Access {
                path: file.clone(),
                source,
            })?;
        }
        Ok(Summary {
            defect_count,
            has_errors: !self.errors.is_empty(),
        })
    }

    /// Finds the defects in one test output.
    fn analyze(&mut self, host: &dyn Host, output: &[u8], defects: &mut Defects) -> Analysis {
        let text = String::from_utf8_lossy(output);
        let mut analysis = Analysis {
            log: String::new(),
            counts: vec![0; defects.names.len()],
            defects: 0,
        };
        match self.checker.style {
            Style::Valgrind => valgrind(&text, defects, &mut analysis),
            Style::Purify => purify(host, &text, defects, &mut analysis),
            Style::DrMemory => dr_memory(&text, &mut analysis),
            Style::BoundsChecker => {
                for message in bounds_checker(&text, &mut analysis) {
                    self.error(host, &message);
                }
            }
            Style::CudaSanitizer => cuda(&text, defects, &mut analysis),
            Style::Address
            | Style::Leak
            | Style::Thread
            | Style::Memory
            | Style::UndefinedBehavior => {
                sanitizer(self.checker.style, &text, defects, &mut analysis);
            }
        }
        analysis
    }
}

/// The times that `DynamicAnalysis.xml` reports.
pub(crate) struct Times {
    pub(crate) started: rcmake_host::FileTime,
    pub(crate) ended: rcmake_host::FileTime,
    pub(crate) elapsed: std::time::Duration,
}

/// Returns `directory` relative to `base` in the `./sub` form of CTest.
fn short_path(base: &Path, directory: &Path) -> String {
    let base = path::from_native_cmake(base);
    let directory = path::from_native_cmake(directory);
    match directory.strip_prefix(base.as_slice()) {
        Some([]) => ".".into(),
        Some(rest) if rest.first() == Some(&b'/') => format!(".{}", BString::from(rest)),
        _ => directory.to_string(),
    }
}

/// Splits a path in CMake form into its directory and file name.
fn split_file(file: &[u8]) -> (&[u8], &[u8]) {
    match file.iter().rposition(|&byte| byte == b'/') {
        Some(position) => (
            file.get(..position).unwrap_or_default(),
            file.get(position + 1..).unwrap_or_default(),
        ),
        None => (b".", file),
    }
}

/// Lists the files in `directory` whose names start with `prefix` and have more text after it.
fn glob(host: &dyn Host, directory: &[u8], prefix: &[u8]) -> Vec<BString> {
    let Ok(entries) = host.read_dir(&path::to_native(directory)) else {
        return Vec::new();
    };
    let mut files: Vec<BString> = entries
        .into_iter()
        .filter(|entry| {
            entry.kind != FileKind::Dir
                && entry.name.len() > prefix.len()
                && entry.name.starts_with(prefix)
        })
        .map(|entry| [directory, b"/", entry.name.as_slice()].concat().into())
        .collect();
    files.sort();
    files
}

/// Splits text into lines without the line ends.
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    text.split(|&byte| byte == b'\n')
        .filter(move |_| !text.is_empty())
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn text_lines(text: &str) -> impl Iterator<Item = &str> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.split('\n')
        .filter(move |_| !text.is_empty())
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// A compiled pattern that does not fail on a step limit.
struct Pattern(Option<Regex>);

impl Pattern {
    fn new(pattern: &str) -> Self {
        Self(Regex::new(pattern.as_bytes()).ok())
    }

    fn captures(&self, line: &str) -> Option<rcmake_regex::Captures> {
        let mut budget = REGEX_STEPS;
        self.0
            .as_ref()?
            .find_at(line.as_bytes(), 0, MatchOptions::default(), &mut budget)
            .ok()
            .flatten()
    }

    fn matches(&self, line: &str) -> bool {
        self.captures(line).is_some()
    }

    fn group(&self, line: &str, group: usize) -> Option<String> {
        let captures = self.captures(line)?;
        let (start, end) = (*captures.groups.get(group)?)?;
        line.get(start..end).map(ToOwned::to_owned)
    }
}

fn mark(analysis: &mut Analysis, defects: &Defects, index: usize, line: &str) {
    let _ = write!(analysis.log, "<b>{}</b> ", defects.short(index));
    analysis.add(index);
    let _ = writeln!(analysis.log, "{line}");
}

fn sanitizer(style: Style, text: &str, defects: &mut Defects, analysis: &mut Analysis) {
    let warning = Pattern::new(match style {
        Style::Address => "ERROR: AddressSanitizer: (.*) on.*",
        Style::Thread => "WARNING: ThreadSanitizer: (.*) \\(pid=.*\\)",
        Style::Memory => "WARNING: MemorySanitizer: (.*)",
        Style::UndefinedBehavior => "runtime error: (.*)",
        _ => "",
    });
    let leak = Pattern::new("(Direct|Indirect) leak of .*");
    for line in text_lines(text) {
        let found = leak
            .group(line, 1)
            .map(|kind| format!("{kind} leak"))
            .or_else(|| {
                (style != Style::Leak)
                    .then(|| warning.group(line, 1))
                    .flatten()
            })
            .filter(|found| !found.is_empty());
        match found {
            Some(found) => {
                let index = defects.find_or_add(&found);
                mark(analysis, defects, index, line);
            }
            None => {
                let _ = writeln!(analysis.log, "{line}");
            }
        }
    }
}

fn purify(host: &dyn Host, text: &str, defects: &Defects, analysis: &mut Analysis) {
    let fault = Pattern::new("^\\[[WEI]\\] ([A-Z][A-Z][A-Z][A-Z]*): ");
    for line in text_lines(text) {
        if let Some(name) = fault.group(line, 1) {
            match defects.names.iter().position(|(short, _)| *short == name) {
                Some(index) => {
                    mark(analysis, defects, index, line);
                    continue;
                }
                None => {
                    host.write_out(
                        Stream::Stderr,
                        format!("Unknown Purify memory fault: {name}\n").as_bytes(),
                    );
                    let _ = writeln!(analysis.log, "*** Unknown Purify memory fault: {name}");
                }
            }
        }
        let _ = writeln!(analysis.log, "{line}");
    }
}

fn valgrind(text: &str, defects: &Defects, analysis: &mut Analysis) {
    let valgrind_line = Pattern::new("^==[0-9][0-9]*==");
    let rules: Vec<(Pattern, usize)> = [
        ("== .*Invalid free\\(\\) / delete / delete\\[\\]", FIM),
        ("== .*Mismatched free\\(\\) / delete / delete \\[\\]", FMM),
        ("== .*Mismatched new/delete size", FMM),
        (
            "== .*[0-9,]+ bytes in [0-9,]+ blocks are definitely lost in loss record [0-9,]+ of [0-9,]+",
            MLK,
        ),
        (
            "== .*[0-9,]+ \\([0-9,]+ direct, [0-9,]+ indirect\\) bytes in [0-9,]+ blocks are definitely lost in loss record [0-9,]+ of [0-9,]+",
            MLK,
        ),
        (
            "== .*Syscall param .* (contains|points to) unaddressable byte\\(s\\)",
            PAR,
        ),
        (
            "== .*[0-9,]+ bytes in [0-9,]+ blocks are possibly lost in loss record [0-9,]+ of [0-9,]+",
            MPK,
        ),
        (
            "== .*[0-9,]+ bytes in [0-9,]+ blocks are still reachable in loss record [0-9,]+ of [0-9,]+",
            MPK,
        ),
        (
            "== .*Conditional jump or move depends on uninitiali[sz]ed value\\(s\\)",
            UMC,
        ),
        ("== .*Use of uninitiali[sz]ed value of size [0-9,]+", UMR),
        ("== .*Invalid read of size [0-9,]+", UMR),
        ("== .*Jump to the invalid address ", UMR),
        (
            "== .*Syscall param .* contains uninitiali[sz]ed or unaddressable byte\\(s\\)",
            UMR,
        ),
        ("== .*Syscall param .* uninitiali[sz]ed", UMR),
        ("== .*Invalid write of size [0-9,]+", IPW),
        (
            "== .*pthread_mutex_unlock: mutex is locked by a different thread",
            ABR,
        ),
    ]
    .into_iter()
    .map(|(pattern, defect)| (Pattern::new(pattern), defect))
    .collect();
    let mut other = Vec::new();
    for line in text_lines(text) {
        if !valgrind_line.matches(line) {
            other.push(line);
            continue;
        }
        match rules.iter().find(|(pattern, _)| pattern.matches(line)) {
            Some(&(_, defect)) => mark(analysis, defects, defect, line),
            None => {
                let _ = writeln!(analysis.log, "{line}");
            }
        }
    }
    for line in other {
        let _ = writeln!(analysis.log, "{line}");
    }
}

fn dr_memory(text: &str, analysis: &mut Analysis) {
    let error = Pattern::new("^Error #[0-9]+");
    for line in text_lines(text) {
        let _ = writeln!(analysis.log, "{line}");
        if !error.matches(line) {
            continue;
        }
        if line.contains("UNADDRESSABLE ACCESS") || line.contains("UNINITIALIZED READ") {
            analysis.add(UMR);
        } else if line.contains("LEAK") {
            analysis.add(MLK);
        } else if line.contains("INVALID HEAP ARGUMENT") {
            analysis.add(FMM);
        } else {
            analysis.defects += 1;
        }
    }
}

/// Reads the BoundsChecker XML after the marker line. Returns the error messages.
fn bounds_checker(text: &str, analysis: &mut Analysis) -> Vec<String> {
    let mut errors = Vec::new();
    let mut document = String::new();
    let mut after_marker = false;
    for line in text_lines(text) {
        if after_marker {
            if !line.contains("TargetArgs=") {
                document.push_str(line);
            }
        } else if line == BOUNDS_CHECKER_MARKER {
            after_marker = true;
        }
    }
    let mut log = String::new();
    let mut found = Vec::new();
    let mut elements = 0;
    let mut rest = document.as_str();
    while let Some(start) = rest.find('<') {
        let tail = rest.get(start + 1..).unwrap_or_default();
        let Some(end) = tail.find('>') else {
            break;
        };
        let tag = tail.get(..end).unwrap_or_default();
        rest = tail.get(end + 1..).unwrap_or_default();
        if tag.starts_with(['/', '?', '!']) {
            continue;
        }
        elements += 1;
        let tag = tag.strip_suffix('/').unwrap_or(tag);
        let (name, attributes) = parse_tag(tag);
        if name == "MemoryLeak" || name == "ResourceLeak" {
            found.push(MLK);
        } else if name == "Error" || name == "Dangling Pointer" {
            let category = attributes
                .iter()
                .find(|(key, _)| key == "ErrorCategory")
                .map(|(_, value)| value.as_str());
            match category {
                None => {
                    found.push(ABW);
                    errors.push("No Category found in Bounds checker XML".to_owned());
                }
                Some(category) => found.push(match category {
                    "Write Overrun" | "Memory Overrun" => ABW,
                    "Read Overrun" => ABR,
                    "Allocation Conflict" => FMM,
                    "Bad Pointer Use" => FMW,
                    "Dangling Pointer" => FMR,
                    _ => ABW,
                }),
            }
        }
        let _ = writeln!(log, "{name}:");
        for (key, value) in &attributes {
            let _ = writeln!(log, "   {key} - {value}");
        }
        log.push('\n');
    }
    if elements == 0 {
        errors.push("Error parsing XML in stream at line 1: no element found".to_owned());
    }
    for defect in found {
        analysis.add(defect);
    }
    if analysis.defects > 0 {
        analysis.log = log;
    }
    errors
}

/// Splits an XML start tag into its name and `key="value"` attributes.
fn parse_tag(tag: &str) -> (String, Vec<(String, String)>) {
    let name_end = tag
        .find(|character: char| character.is_whitespace())
        .unwrap_or(tag.len());
    let name = tag.get(..name_end).unwrap_or_default().to_owned();
    let mut attributes = Vec::new();
    let mut rest = tag.get(name_end..).unwrap_or_default();
    while let Some(equals) = rest.find('=') {
        let key = rest.get(..equals).unwrap_or_default().trim().to_owned();
        let after = rest.get(equals + 1..).unwrap_or_default().trim_start();
        let Some(quote) = after
            .chars()
            .next()
            .filter(|quote| *quote == '"' || *quote == '\'')
        else {
            break;
        };
        let value_text = after.get(1..).unwrap_or_default();
        let Some(close) = value_text.find(quote) else {
            break;
        };
        let value = value_text
            .get(..close)
            .unwrap_or_default()
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        attributes.push((key, value));
        rest = value_text.get(close + 1..).unwrap_or_default();
    }
    (name, attributes)
}

fn cuda(text: &str, defects: &mut Defects, analysis: &mut Analysis) {
    let memcheck_line = Pattern::new("^========");
    let leak = Pattern::new("== Leaked [0-9,]+ bytes at");
    let matchers: Vec<Pattern> = [
        "== Malloc/Free error encountered: (.*)",
        "== Program hit error ([^ ]*).* on CUDA API call to",
        "== Program hit ([^ ]*).* on CUDA API call to",
        "== (Invalid .*) of size [0-9,]+",
        "== (Fatal UVM [CG]PU fault)",
        "== .* (Potential .* hazard detected)",
        "== .* (Race reported)",
        "== (Barrier error)",
        "== (Uninitialized .* memory read)",
        "== (Unused memory)",
        "== (Host API memory access error)",
        "== ([A-Z][a-z].*)",
    ]
    .into_iter()
    .map(Pattern::new)
    .collect();
    let false_positives: Vec<Pattern> = [
        "== Error: No attachable process found.*timed-out",
        "== Default timeout can be adjusted with --launch-timeout",
        "== Error: Target application terminated before first instrumented API",
        "== Tracking kernels launched by child processes requires",
    ]
    .into_iter()
    .map(Pattern::new)
    .collect();
    let mut other = Vec::new();
    for line in text_lines(text) {
        if !memcheck_line.matches(line) {
            other.push(line);
            continue;
        }
        let found = if leak.matches(line) {
            Some(defects.find_or_add("Memory leak"))
        } else {
            matchers
                .iter()
                .find(|pattern| pattern.matches(line))
                .filter(|_| !false_positives.iter().any(|pattern| pattern.matches(line)))
                .and_then(|pattern| pattern.group(line, 1))
                .map(|name| defects.find_or_add(&name))
        };
        match found {
            Some(index) => mark(analysis, defects, index, line),
            None => {
                let _ = writeln!(analysis.log, "{line}");
            }
        }
    }
    for line in other {
        let _ = writeln!(analysis.log, "{line}");
    }
}

#[cfg(test)]
mod tests;
