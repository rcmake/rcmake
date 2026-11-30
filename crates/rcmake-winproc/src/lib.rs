//! Windows process queries and a handle-isolated detached launch for
//! direct-build instrumentation (ADR-056).
//!
//! When a native build tool such as `ninja` runs the instrumentation start
//! step directly, CMake 4.5.1 uses three libuv process operations:
//!
//! - `uv_os_getppid` finds the build tool process.
//! - `uv_kill(pid, 0)` checks whether the build tool still runs.
//! - `uv_disable_stdio_inheritance` stops the detached collector from holding
//!   the output pipe of the build tool open.
//!
//! Safe Rust has no Windows API for these operations. This crate gives a safe
//! API for them. All `unsafe` code is in the private `ffi` module
//! (`src/ffi.rs`), which compiles only on Windows. On other targets, the crate
//! has only the platform-neutral helpers, so their unit tests run everywhere.

// On other targets only the unit tests call the platform-neutral helpers.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

#[cfg(windows)]
mod ffi;

/// The maximum length of a `CreateProcessW` command line, in UTF-16 code
/// units, including the terminating NUL.
const MAX_COMMAND_LINE: usize = 32_767;

/// One row of a process snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessEntry {
    /// The process identifier.
    pub pid: u32,
    /// The identifier of the process that created this process. Windows does
    /// not update it when that process exits, so the value can be stale.
    pub parent_pid: u32,
    /// The image file name, for example `ninja.exe`.
    pub exe: String,
}

/// Find the build tool ancestor of `pid` in `snapshot`.
///
/// The walk starts at the parent of `pid`. While the image name of that
/// ancestor is in `skip` (ASCII case-insensitive), the walk moves one more
/// level up. The function returns the first ancestor whose name is not in
/// `skip`. If that ancestor is not in the snapshot (it exited), the function
/// still returns its identifier, as `uv_os_getppid` does.
///
/// `creation_time` gives the creation time of a process, or `None` when it is
/// not known. A process cannot start before the process that created it. So
/// when both times are known and the parent started later than the child,
/// the parent exited and a new process reuses its identifier.
///
/// The function returns `None` when `pid` or a skipped ancestor is not in the
/// snapshot, when a parent identifier is 0, when the walk finds a cycle or a
/// parent that started after its child (a reused identifier), or when the
/// walk examines `max_depth` parents and all of them are in `skip`.
#[must_use]
pub fn ancestor_in_snapshot(
    snapshot: &[ProcessEntry],
    pid: u32,
    skip: &[&str],
    max_depth: usize,
    creation_time: impl Fn(u32) -> Option<u64>,
) -> Option<u32> {
    let find = |id: u32| snapshot.iter().find(|entry| entry.pid == id);
    let mut visited = vec![pid];
    let mut current = pid;
    let mut current_time = creation_time(pid);
    for _ in 0..max_depth {
        let parent = find(current)?.parent_pid;
        if parent == 0 || visited.contains(&parent) {
            return None;
        }
        let Some(entry) = find(parent) else {
            return Some(parent);
        };
        let parent_time = creation_time(parent);
        if let (Some(parent_time), Some(child_time)) = (parent_time, current_time)
            && parent_time > child_time
        {
            return None;
        }
        if !skip.iter().any(|name| entry.exe.eq_ignore_ascii_case(name)) {
            return Some(parent);
        }
        visited.push(parent);
        current = parent;
        current_time = parent_time;
    }
    None
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Return `value` as UTF-16 code units, with no terminating NUL.
///
/// On Windows the conversion is lossless. On other targets (unit tests only),
/// `value` must be valid Unicode.
fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        Ok(value.encode_wide().collect())
    }
    #[cfg(not(windows))]
    {
        value
            .to_str()
            .map(|text| text.encode_utf16().collect())
            .ok_or_else(|| invalid_input(format!("{} is not valid Unicode", value.display())))
    }
}

/// Return `value` as NUL-terminated UTF-16. Reject embedded NUL characters.
fn wide_terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units = wide(value)?;
    if units.contains(&0) {
        return Err(invalid_input(format!(
            "{} contains a NUL character",
            value.display()
        )));
    }
    units.push(0);
    Ok(units)
}

/// Build the NUL-terminated `CreateProcessW` command line for `exe` and
/// `args`.
///
/// The first word is the quoted `exe` path. Each argument uses the Microsoft
/// C runtime quoting rules of [`rcmake_base::shell::windows_argument`].
fn command_line(exe: &Path, args: &[OsString]) -> io::Result<Vec<u16>> {
    let program = exe
        .to_str()
        .ok_or_else(|| invalid_input(format!("{} is not valid Unicode", exe.display())))?;
    if program.contains('"') {
        return Err(invalid_input(format!(
            "the program path {program} contains a quotation mark"
        )));
    }
    let mut bytes = Vec::new();
    rcmake_base::shell::windows_argument(program.as_bytes(), &mut bytes, true);
    for arg in args {
        let text = arg
            .to_str()
            .ok_or_else(|| invalid_input(format!("{} is not valid Unicode", arg.display())))?;
        bytes.push(b' ');
        rcmake_base::shell::windows_argument(text.as_bytes(), &mut bytes, false);
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| invalid_input("the quoted command line is not valid UTF-8"))?;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    if units.contains(&0) {
        return Err(invalid_input("the command line contains a NUL character"));
    }
    units.push(0);
    if units.len() > MAX_COMMAND_LINE {
        return Err(invalid_input(format!(
            "the command line has {} UTF-16 code units; the limit is {MAX_COMMAND_LINE}",
            units.len()
        )));
    }
    Ok(units)
}

/// Fold one UTF-16 code unit for the case-insensitive sort of environment
/// names.
///
/// Windows compares environment names with `CompareStringOrdinal` and
/// `bIgnoreCase = TRUE`, which maps each UTF-16 code unit to one upper-case
/// code unit. Here a code unit maps to its Unicode upper case when that upper
/// case is one code unit, for example `é` to `É`. Surrogates, and characters
/// whose upper case has more than one character (for example `ß`), do not
/// change.
fn fold(unit: u16) -> u16 {
    let Some(character) = char::from_u32(u32::from(unit)) else {
        return unit;
    };
    let mut upper = character.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) => u16::try_from(u32::from(single)).unwrap_or(unit),
        _ => unit,
    }
}

/// Build a `CREATE_UNICODE_ENVIRONMENT` block from `env`.
///
/// The block has one `NAME=value` string per variable, sorted by name without
/// regard to case (see [`fold`]), and ends with two NUL code units. When two
/// names are equal without regard to case, the later entry wins.
fn environment_block(env: &[(OsString, OsString)]) -> io::Result<Vec<u16>> {
    let mut entries = Vec::with_capacity(env.len());
    for (name, value) in env {
        let name_units = wide(name)?;
        let value_units = wide(value)?;
        let has_inner_equals = name_units
            .iter()
            .skip(1)
            .any(|&unit| unit == u16::from(b'='));
        if name_units.is_empty() || has_inner_equals || name_units.contains(&0) {
            return Err(invalid_input(format!(
                "invalid environment variable name {}",
                name.display()
            )));
        }
        if value_units.contains(&0) {
            return Err(invalid_input(format!(
                "the value of environment variable {} contains a NUL character",
                name.display()
            )));
        }
        let key: Vec<u16> = name_units.iter().copied().map(fold).collect();
        entries.push((key, name_units, value_units));
    }
    // A stable sort keeps the input order of equal names, so the last entry
    // of each run of equal names is the later one.
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut block = Vec::new();
    let mut iter = entries.iter().peekable();
    while let Some((key, name, value)) = iter.next() {
        if iter.peek().is_some_and(|next| next.0 == *key) {
            continue;
        }
        block.extend_from_slice(name);
        block.push(u16::from(b'='));
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Return the number of physical processor cores, or `None` when Windows
/// does not report it.
///
/// `cmake_host_system_information(QUERY NUMBER_OF_PHYSICAL_CORES)` uses this
/// count. Rust `std` gives only the logical processor count.
#[cfg(windows)]
#[must_use]
pub fn physical_core_count() -> Option<u32> {
    ffi::physical_core_count().ok().filter(|&count| count > 0)
}

/// Take one snapshot of all processes on the system.
///
/// # Errors
///
/// Returns the Win32 error of `CreateToolhelp32Snapshot` or `Process32NextW`.
#[cfg(windows)]
pub fn process_snapshot() -> io::Result<Vec<ProcessEntry>> {
    ffi::process_snapshot()
}

/// Find the build tool ancestor of `pid`. See [`ancestor_in_snapshot`] for
/// the rules.
///
/// One `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` serves the whole walk.
/// The `GetProcessTimes` creation times of the processes on the walk detect a
/// reused parent identifier. A process that this process cannot open has no
/// known creation time, so the walk does not check it.
///
/// # Errors
///
/// Returns the Win32 error when the process snapshot fails.
#[cfg(windows)]
pub fn build_tool_ancestor(pid: u32, skip: &[&str], max_depth: usize) -> io::Result<Option<u32>> {
    let snapshot = ffi::process_snapshot()?;
    let creation_time = |id: u32| {
        ProcessHandle::open(id)
            .ok()
            .flatten()
            .and_then(|handle| handle.creation_time().ok())
    };
    Ok(ancestor_in_snapshot(
        &snapshot,
        pid,
        skip,
        max_depth,
        creation_time,
    ))
}

/// A process handle with at least `SYNCHRONIZE |
/// PROCESS_QUERY_LIMITED_INFORMATION` access. Dropping the value closes the
/// handle.
#[cfg(windows)]
#[derive(Debug)]
pub struct ProcessHandle(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl ProcessHandle {
    /// Open the process `pid`.
    ///
    /// Returns `Ok(None)` when no process has this identifier, and for the
    /// System Idle Process (identifier 0). A process that exited stays
    /// openable while another handle to it is open.
    ///
    /// # Errors
    ///
    /// Returns the Win32 error of `OpenProcess`, for example
    /// `ERROR_ACCESS_DENIED` for a protected process.
    pub fn open(pid: u32) -> io::Result<Option<Self>> {
        Ok(ffi::open_process(pid)?.map(Self))
    }

    /// Return the `GetProcessTimes` creation time in 100 ns ticks since
    /// 1601-01-01 (UTC). A new process that reuses the identifier has a
    /// different creation time, so the value identifies the process.
    ///
    /// # Errors
    ///
    /// Returns the Win32 error of `GetProcessTimes`.
    pub fn creation_time(&self) -> io::Result<u64> {
        ffi::creation_time(&self.0)
    }

    /// Return whether the process still runs.
    ///
    /// # Errors
    ///
    /// Returns the Win32 error when `WaitForSingleObject` fails.
    pub fn is_running(&self) -> io::Result<bool> {
        Ok(!ffi::has_exited(&self.0)?)
    }

    /// Block until the process exits.
    ///
    /// # Errors
    ///
    /// Returns the Win32 error when `WaitForSingleObject` fails.
    pub fn wait(&self) -> io::Result<()> {
        ffi::wait_for_exit(&self.0)
    }
}

/// A process that [`spawn_detached_isolated`] started.
///
/// The value keeps the process handle of `CreateProcessW`. While the handle is
/// open, Windows does not give the identifier to a new process, so
/// [`SpawnedProcess::terminate`] stops this exact process. Dropping the value
/// closes the handle. The process keeps running.
#[cfg(windows)]
#[derive(Debug)]
pub struct SpawnedProcess {
    pid: u32,
    handle: ProcessHandle,
}

#[cfg(windows)]
impl SpawnedProcess {
    /// Return the process identifier.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Return the process handle, for example to wait for the process.
    #[must_use]
    pub fn handle(&self) -> &ProcessHandle {
        &self.handle
    }

    /// Stop the process with exit code 1 (`TerminateProcess`), as libuv does
    /// for `SIGKILL`. The call does not wait for the exit. A process that
    /// already exited is not an error.
    ///
    /// # Errors
    ///
    /// Returns the Win32 error of `TerminateProcess` when the process still
    /// runs.
    pub fn terminate(&self) -> io::Result<()> {
        match ffi::terminate(&self.handle.0) {
            Ok(()) => Ok(()),
            // `TerminateProcess` gives `ERROR_ACCESS_DENIED` for a process
            // that already exited.
            Err(_) if !self.handle.is_running()? => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Start `exe` with `args` as a detached process.
///
/// The child gets exactly three standard handles: `NUL` for stdin and stdout,
/// and a copy of `stderr`. `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` limits
/// inheritance to these handles, so the child does not hold any other
/// inheritable handle of this process, for example the output pipe of a
/// parent build tool. The child runs in `cwd` with exactly the variables in
/// `env`, in a new process group, and with no console.
///
/// The child stays in the job of this process. The function does not pass
/// `CREATE_BREAKAWAY_FROM_JOB`, because jobs without `BREAKAWAY_OK` reject it.
///
/// The returned [`SpawnedProcess`] keeps the process handle, so a cleanup can
/// stop this exact child even when its identifier is reused later.
///
/// # Errors
///
/// Returns `InvalidInput` when a path, argument, or variable contains a NUL
/// character or is not valid Unicode, or when the command line is too long.
/// Returns the Win32 error when a Win32 call fails.
#[cfg(windows)]
pub fn spawn_detached_isolated(
    exe: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &[(OsString, OsString)],
    stderr: &std::fs::File,
) -> io::Result<SpawnedProcess> {
    let application = wide_terminated(exe.as_os_str())?;
    let command_line = command_line(exe, args)?;
    let environment = environment_block(env)?;
    let directory = wide_terminated(cwd.as_os_str())?;
    let (pid, process) = ffi::spawn_isolated(
        &ffi::LaunchSpec {
            application: &application,
            environment: &environment,
            directory: &directory,
            stderr,
        },
        command_line,
    )?;
    Ok(SpawnedProcess {
        pid,
        handle: ProcessHandle(process),
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::{ProcessEntry, ancestor_in_snapshot, command_line, environment_block};

    fn entry(pid: u32, parent_pid: u32, exe: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid,
            exe: exe.to_owned(),
        }
    }

    fn text(units: &[u16]) -> String {
        String::from_utf16_lossy(units)
    }

    fn no_time(_pid: u32) -> Option<u64> {
        None
    }

    fn launcher_chain() -> Vec<ProcessEntry> {
        vec![
            entry(10, 1, "explorer.exe"),
            entry(20, 10, "ninja.exe"),
            entry(30, 20, "CTEST.EXE"),
            entry(40, 30, "rcmake.exe"),
        ]
    }

    #[test]
    fn walk_skips_launchers_and_returns_build_tool() {
        let snapshot = launcher_chain();
        let skip = ["ctest.exe", "cmake.exe", "rcmake.exe", "cmd.exe"];
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, no_time),
            Some(20)
        );
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &[], 1, no_time),
            Some(30)
        );
    }

    #[test]
    fn walk_stops_at_depth_limit_and_unknown_start() {
        let snapshot = launcher_chain();
        let skip = ["ctest.exe", "ninja.exe"];
        assert_eq!(ancestor_in_snapshot(&snapshot, 40, &skip, 1, no_time), None);
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 3, no_time),
            Some(10)
        );
        assert_eq!(ancestor_in_snapshot(&snapshot, 99, &skip, 6, no_time), None);
        assert_eq!(ancestor_in_snapshot(&snapshot, 40, &skip, 0, no_time), None);
    }

    #[test]
    fn walk_reports_exited_parent_and_rejects_zero_parent() {
        let snapshot = vec![entry(40, 777, "rcmake.exe"), entry(50, 0, "rcmake.exe")];
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &["ctest.exe"], 6, no_time),
            Some(777)
        );
        assert_eq!(ancestor_in_snapshot(&snapshot, 50, &[], 6, no_time), None);
    }

    #[test]
    fn walk_stops_on_reused_identifier_cycle() {
        let snapshot = vec![
            entry(40, 30, "rcmake.exe"),
            entry(30, 20, "ctest.exe"),
            entry(20, 30, "cmd.exe"),
        ];
        let skip = ["ctest.exe", "cmd.exe"];
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 100, no_time),
            None
        );
        let self_parent = vec![entry(40, 40, "rcmake.exe")];
        assert_eq!(
            ancestor_in_snapshot(&self_parent, 40, &[], 6, no_time),
            None
        );
    }

    #[test]
    fn walk_rejects_a_parent_that_started_after_its_child() {
        let snapshot = launcher_chain();
        let skip = ["ctest.exe", "rcmake.exe"];
        // 10 explorer, 20 ninja, 30 ctest, 40 rcmake: each parent is older.
        let ordered = |pid: u32| Some(u64::from(pid));
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, ordered),
            Some(20)
        );
        // A parent with the same creation time as its child is valid.
        let same = |_pid: u32| Some(7);
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, same),
            Some(20)
        );
        // Ninja exited, and a new process reuses PID 20.
        let reused_tool = |pid: u32| Some(if pid == 20 { 99 } else { u64::from(pid) });
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, reused_tool),
            None
        );
        // The ctest launcher exited, and a new process reuses PID 30.
        let reused_launcher = |pid: u32| Some(if pid == 30 { 99 } else { u64::from(pid) });
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, reused_launcher),
            None
        );
        // An unknown time skips the check for that pair only.
        let unknown_launcher = |pid: u32| (pid != 30).then_some(u64::from(pid));
        assert_eq!(
            ancestor_in_snapshot(&snapshot, 40, &skip, 6, unknown_launcher),
            Some(20)
        );
    }

    #[test]
    fn command_line_quotes_program_and_arguments() -> std::io::Result<()> {
        let args = [
            OsString::from("--build-dir"),
            OsString::from("C:/my build"),
            OsString::from(""),
            OsString::from(r#"say "hi""#),
            OsString::from(r"trailing\ slash\"),
        ];
        let line = command_line(Path::new(r"C:\Program Files\rcmake\ctest.exe"), &args)?;
        assert_eq!(line.last(), Some(&0));
        assert_eq!(
            text(line.split_last().map_or(&[][..], |(_, rest)| rest)),
            r#""C:\Program Files\rcmake\ctest.exe" --build-dir "C:/my build" "" "say \"hi\"" "trailing\ slash\\""#
        );
        let plain = command_line(Path::new(r"C:\bin\ctest.exe"), &[])?;
        assert_eq!(text(&plain), "\"C:\\bin\\ctest.exe\"\0");
        Ok(())
    }

    #[test]
    fn command_line_rejects_nul_quote_and_overlong_input() {
        let nul = [OsString::from("a\0b")];
        assert!(command_line(Path::new("C:/ctest.exe"), &nul).is_err());
        assert!(command_line(Path::new("C:/a\"b.exe"), &[]).is_err());
        let long = [OsString::from("x".repeat(40_000))];
        assert!(command_line(Path::new("C:/ctest.exe"), &long).is_err());
    }

    #[test]
    fn environment_block_sorts_without_case_and_last_entry_wins() -> std::io::Result<()> {
        let env = [
            (OsString::from("path"), OsString::from("C:/one")),
            (OsString::from("=C:"), OsString::from(r"C:\work")),
            (OsString::from("Zed"), OsString::from("z")),
            (OsString::from("alpha"), OsString::from("a")),
            (OsString::from("PATH"), OsString::from("C:/two")),
        ];
        let block = environment_block(&env)?;
        assert_eq!(
            text(&block),
            "=C:=C:\\work\0alpha=a\0PATH=C:/two\0Zed=z\0\0"
        );
        Ok(())
    }

    #[test]
    fn environment_block_folds_unicode_case_per_code_unit() -> std::io::Result<()> {
        let env = [
            (OsString::from("\u{e9}clair"), OsString::from("e")),
            (OsString::from("stra\u{df}e"), OsString::from("1")),
            (OsString::from("caf\u{e9}"), OsString::from("a")),
            (OsString::from("STRASSE"), OsString::from("2")),
            (OsString::from("CAF\u{c9}"), OsString::from("b")),
            (OsString::from("\u{3c3}igma"), OsString::from("s")),
            (OsString::from("\u{3a3}IGMA"), OsString::from("S")),
        ];
        let block = environment_block(&env)?;
        // `caf\u{e9}` and `CAF\u{c9}` are one name, and the later entry wins.
        // `\u{df}` has a two-character upper case, so `stra\u{df}e` and
        // `STRASSE` are different names, as in `CompareStringOrdinal`.
        assert_eq!(
            text(&block),
            "CAF\u{c9}=b\0STRASSE=2\0stra\u{df}e=1\0\u{e9}clair=e\0\u{3a3}IGMA=S\0\0"
        );
        Ok(())
    }

    #[test]
    fn environment_block_handles_empty_and_rejects_invalid_names() -> std::io::Result<()> {
        assert_eq!(environment_block(&[])?, vec![0, 0]);
        for (name, value) in [("", "v"), ("A=B", "v"), ("A\0", "v"), ("A", "v\0")] {
            let env = [(OsString::from(name), OsString::from(value))];
            assert!(environment_block(&env).is_err(), "{name:?}={value:?}");
        }
        Ok(())
    }
}
