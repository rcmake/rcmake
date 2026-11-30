//! Audited Win32 calls for `rcmake-winproc` (ADR-056).
//!
//! This file is the only file in the workspace that can contain `unsafe`
//! code. `tools/measure/licence_scan.py` rejects `unsafe` in all other files.
//!
//! Rules for this file:
//!
//! - Each `unsafe` block has a `SAFETY:` comment.
//! - Each handle that a Win32 call returns goes into an `OwnedHandle`
//!   immediately, so `Drop` closes it on every path, including error paths.
//! - Each Win32 failure becomes an `io::Error` with the Win32 error code.

#![allow(unsafe_code, reason = "ADR-056: audited Win32 process FFI")]

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_EVENT, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetProcessTimes, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcess, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::ProcessEntry;

/// Return the Win32 error code of `error`, when its HRESULT has
/// `FACILITY_WIN32`.
fn win32_code(error: &windows::core::Error) -> Option<u32> {
    let code = error.code().0.cast_unsigned();
    (code & 0xFFFF_0000 == 0x8007_0000).then_some(code & 0xFFFF)
}

/// Convert a `windows` error to an `io::Error` that keeps the Win32 code, so
/// `io::Error::kind` and `raw_os_error` work.
///
/// The `From` conversion of the `windows` crate keeps the HRESULT instead.
fn os_error(error: windows::core::Error) -> io::Error {
    match win32_code(&error).and_then(|code| i32::try_from(code).ok()) {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::from_raw_os_error(error.code().0),
    }
}

/// Return the `size_of` value of `T` as the `u32` that Win32 size fields use.
fn size_u32<T>() -> io::Result<u32> {
    u32::try_from(size_of::<T>())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "structure is too large"))
}

/// Borrow `handle` as a Win32 `HANDLE`. The `OwnedHandle` keeps ownership.
fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Return an error when `units` is not NUL-terminated.
fn ensure_terminated(units: &[u16], what: &str) -> io::Result<()> {
    if units.last() == Some(&0) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} is not NUL-terminated"),
        ))
    }
}

fn entry_of(entry: &PROCESSENTRY32W) -> ProcessEntry {
    let name = &entry.szExeFile;
    let length = name
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name.len());
    ProcessEntry {
        pid: entry.th32ProcessID,
        parent_pid: entry.th32ParentProcessID,
        exe: String::from_utf16_lossy(name.get(..length).unwrap_or_default()),
    }
}

/// Count the processor cores, as `kwsys::SystemInformation::CPUCountWindows`
/// does: the `RelationProcessorCore` records of
/// `GetLogicalProcessorInformation` that have a nonzero processor mask.
pub(crate) fn physical_core_count() -> io::Result<u32> {
    let record = size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let mut length = 0u32;
    // SAFETY: A `None` buffer with a zero length asks only for the required
    // length. `length` is a writable `u32` that lives for the call.
    match unsafe { GetLogicalProcessorInformation(None, &mut length) } {
        Ok(()) => return Ok(0),
        Err(error) if win32_code(&error) == Some(ERROR_INSUFFICIENT_BUFFER.0) => {}
        Err(error) => return Err(os_error(error)),
    }
    let count = usize::try_from(length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "length is too large"))?
        / record;
    let mut records = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); count];
    let mut length = count
        .checked_mul(record)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "length is too large"))?;
    // SAFETY: `records` is a writable buffer of `count` records, which is
    // `length` bytes. The call writes at most `length` bytes, then stores the
    // number of bytes that it wrote in `length`.
    unsafe { GetLogicalProcessorInformation(Some(records.as_mut_ptr()), &mut length) }
        .map_err(os_error)?;
    let written = usize::try_from(length).unwrap_or(0) / record;
    let cores = records
        .iter()
        .take(written)
        .filter(|info| info.Relationship == RelationProcessorCore && info.ProcessorMask != 0)
        .count();
    Ok(u32::try_from(cores).unwrap_or(u32::MAX))
}

/// Take one `TH32CS_SNAPPROCESS` snapshot and return all its rows.
pub(crate) fn process_snapshot() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: The call has no pointer arguments. On success it returns a new
    // snapshot handle that this function owns.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(os_error)?;
    // SAFETY: The call above succeeded, so `handle` is a valid, open handle
    // that nothing else owns. `OwnedHandle` closes it once, on drop.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(handle.0) };

    let mut entry = PROCESSENTRY32W {
        dwSize: size_u32::<PROCESSENTRY32W>()?,
        ..PROCESSENTRY32W::default()
    };
    let mut entries = Vec::new();
    // SAFETY: `snapshot` is an open process snapshot. `entry` is a writable
    // `PROCESSENTRY32W` with `dwSize` set, as the API requires.
    let mut step = unsafe { Process32FirstW(raw(&snapshot), &mut entry) };
    loop {
        match step {
            Ok(()) => entries.push(entry_of(&entry)),
            Err(error) if win32_code(&error) == Some(ERROR_NO_MORE_FILES.0) => {
                return Ok(entries);
            }
            Err(error) => return Err(os_error(error)),
        }
        // SAFETY: The same conditions as for `Process32FirstW` above apply.
        step = unsafe { Process32NextW(raw(&snapshot), &mut entry) };
    }
}

/// Open `pid` with `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`.
/// Return `Ok(None)` when no process has this identifier.
pub(crate) fn open_process(pid: u32) -> io::Result<Option<OwnedHandle>> {
    if pid == 0 {
        return Ok(None);
    }
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: The call has no pointer arguments. On success it returns a new
    // process handle that this function owns.
    match unsafe { OpenProcess(access, false, pid) } {
        Ok(handle) => {
            // SAFETY: `OpenProcess` succeeded, so `handle` is a valid, open
            // handle that nothing else owns.
            Ok(Some(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
        }
        Err(error) if win32_code(&error) == Some(ERROR_INVALID_PARAMETER.0) => Ok(None),
        Err(error) => Err(os_error(error)),
    }
}

/// Return the creation time of `process` in 100 ns ticks.
pub(crate) fn creation_time(process: &OwnedHandle) -> io::Result<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `process` is an open process handle with
    // `PROCESS_QUERY_LIMITED_INFORMATION` access. The four pointers point to
    // writable `FILETIME` values on this stack frame.
    unsafe {
        GetProcessTimes(
            raw(process),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .map_err(os_error)?;
    Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

/// Wait for `process` for at most `milliseconds`. Return `true` when the
/// process exited.
fn wait(process: &OwnedHandle, milliseconds: u32) -> io::Result<bool> {
    // SAFETY: `process` is an open process handle with `SYNCHRONIZE` access.
    // The call has no pointer arguments.
    let event: WAIT_EVENT = unsafe { WaitForSingleObject(raw(process), milliseconds) };
    if event == WAIT_OBJECT_0 {
        Ok(true)
    } else if event == WAIT_TIMEOUT {
        Ok(false)
    } else if event == WAIT_FAILED {
        Err(io::Error::last_os_error())
    } else {
        Err(io::Error::other(format!(
            "WaitForSingleObject returned {:#x}",
            event.0
        )))
    }
}

/// Return whether `process` exited, without waiting.
pub(crate) fn has_exited(process: &OwnedHandle) -> io::Result<bool> {
    wait(process, 0)
}

/// Block until `process` exits.
pub(crate) fn wait_for_exit(process: &OwnedHandle) -> io::Result<()> {
    while !wait(process, INFINITE)? {}
    Ok(())
}

/// Stop `process` with exit code 1, as `uv_process_kill` does for `SIGKILL`.
/// `process` must have `PROCESS_TERMINATE` access.
pub(crate) fn terminate(process: &OwnedHandle) -> io::Result<()> {
    // SAFETY: `process` is an open process handle that the borrow keeps open
    // during the call. The call has no pointer arguments.
    unsafe { TerminateProcess(raw(process), 1) }.map_err(os_error)
}

/// An initialized `PROC_THREAD_ATTRIBUTE_LIST` with one
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` entry. `Drop` deletes the list.
///
/// The list keeps a pointer to the handle array, so the structure borrows the
/// array for `'a`. The borrow checker then makes sure that the array does not
/// move and stays alive until the list is deleted, which is after
/// `CreateProcessW` returns.
struct HandleListAttribute<'a> {
    /// The list storage. It is pointer-aligned. Only `list` writes to it.
    _buffer: Vec<usize>,
    /// A pointer into `_buffer`. The heap storage does not move when the
    /// structure moves.
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    /// The borrow of the handle array that the list points to.
    _handles: PhantomData<&'a [HANDLE]>,
}

impl<'a> HandleListAttribute<'a> {
    fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: With no list, the call only writes the required buffer size
        // to `size`, which is a writable `usize`. The documented result is
        // `ERROR_INSUFFICIENT_BUFFER`.
        match unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) } {
            Ok(()) => {}
            Err(error) if win32_code(&error) == Some(ERROR_INSUFFICIENT_BUFFER.0) => {}
            Err(error) => return Err(os_error(error)),
        }
        if size == 0 {
            return Err(io::Error::other(
                "InitializeProcThreadAttributeList returned a size of 0",
            ));
        }
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast::<c_void>());
        // SAFETY: `list` points to a writable, pointer-aligned buffer of at
        // least `size` bytes, as the first call requested.
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
            .map_err(os_error)?;
        // From here, `Drop` deletes the initialized list on every path.
        let attribute = Self {
            _buffer: buffer,
            list,
            _handles: PhantomData,
        };
        // SAFETY: `attribute.list` is initialized for one attribute.
        // `attribute` borrows `handles` for `'a`, so the slice does not move
        // and stays valid until `Drop` deletes the list. `cbsize` is the size
        // of the slice in bytes.
        unsafe {
            UpdateProcThreadAttribute(
                attribute.list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast::<c_void>()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(os_error)?;
        Ok(attribute)
    }
}

impl Drop for HandleListAttribute<'_> {
    fn drop(&mut self) {
        // SAFETY: `new` initialized `self.list`, and `drop` runs only once.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// Open the `NUL` device for reading and writing as an inheritable handle.
fn open_inheritable_nul() -> io::Result<OwnedHandle> {
    let name: Vec<u16> = "NUL".encode_utf16().chain([0]).collect();
    let security = SECURITY_ATTRIBUTES {
        nLength: size_u32::<SECURITY_ATTRIBUTES>()?,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    // SAFETY: `name` is a NUL-terminated UTF-16 string and `security` is a
    // valid `SECURITY_ATTRIBUTES` value. Both live past the call. On success
    // the call returns a new handle that this function owns.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&raw const security),
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(os_error)?;
    // SAFETY: `CreateFileW` succeeded, so `handle` is a valid, open handle
    // that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// Duplicate `file` as an inheritable handle with the same access.
fn duplicate_inheritable(file: &File) -> io::Result<OwnedHandle> {
    // SAFETY: The call has no arguments. It returns a pseudo handle for the
    // current process, which needs no close.
    let current = unsafe { GetCurrentProcess() };
    let mut duplicate = HANDLE::default();
    // SAFETY: `current` is the current-process pseudo handle. The borrowed
    // `file` keeps its handle open during the call. `duplicate` is a writable
    // `HANDLE`. On success the call writes a new handle that this function
    // owns.
    unsafe {
        DuplicateHandle(
            current,
            HANDLE(file.as_raw_handle()),
            current,
            &mut duplicate,
            0,
            true,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(os_error)?;
    // SAFETY: `DuplicateHandle` succeeded, so `duplicate` is a valid, open
    // handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.0) })
}

/// The NUL-terminated wide strings and the stderr file of one launch.
pub(crate) struct LaunchSpec<'a> {
    /// The program path.
    pub(crate) application: &'a [u16],
    /// The `CREATE_UNICODE_ENVIRONMENT` block, terminated by two NULs.
    pub(crate) environment: &'a [u16],
    /// The working directory.
    pub(crate) directory: &'a [u16],
    /// The file that receives the child stderr.
    pub(crate) stderr: &'a File,
}

/// Start the detached child that `spec` and `command_line` describe. The
/// child inherits only `NUL` (stdin and stdout) and a copy of `spec.stderr`.
///
/// Return the process identifier and the process handle of `CreateProcessW`.
/// The handle has `PROCESS_ALL_ACCESS`.
pub(crate) fn spawn_isolated(
    spec: &LaunchSpec<'_>,
    mut command_line: Vec<u16>,
) -> io::Result<(u32, OwnedHandle)> {
    ensure_terminated(spec.application, "the program path")?;
    ensure_terminated(&command_line, "the command line")?;
    ensure_terminated(spec.directory, "the working directory")?;
    if !spec.environment.ends_with(&[0, 0]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the environment block does not end with two NUL characters",
        ));
    }

    // Stdin and stdout share one handle, so the handle list has no duplicate
    // entry. `CreateProcessW` rejects a list with duplicate handles.
    let nul = open_inheritable_nul()?;
    let error_output = duplicate_inheritable(spec.stderr)?;
    // The array stays on this stack frame. `attribute` borrows it until the
    // end of the function, after `CreateProcessW` returns.
    let handles = [raw(&nul), raw(&error_output)];
    let attribute = HandleListAttribute::new(&handles)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_u32::<STARTUPINFOEXW>()?;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = raw(&nul);
    startup.StartupInfo.hStdOutput = raw(&nul);
    startup.StartupInfo.hStdError = raw(&error_output);
    startup.lpAttributeList = attribute.list;
    let flags = EXTENDED_STARTUPINFO_PRESENT
        | DETACHED_PROCESS
        | CREATE_NEW_PROCESS_GROUP
        | CREATE_UNICODE_ENVIRONMENT;
    let mut information = PROCESS_INFORMATION::default();
    // SAFETY:
    // - `application` and `directory` are NUL-terminated (checked above) and
    //   live past the call.
    // - `command_line` is a writable, NUL-terminated buffer, as
    //   `CreateProcessW` requires.
    // - `environment` ends with two NULs, as `CREATE_UNICODE_ENVIRONMENT`
    //   requires.
    // - `startup` is a `STARTUPINFOEXW` with `cb` set to its own size and an
    //   initialized attribute list, as `EXTENDED_STARTUPINFO_PRESENT`
    //   requires. The list handles are open and inheritable.
    // - `information` is a writable `PROCESS_INFORMATION`.
    unsafe {
        CreateProcessW(
            PCWSTR(spec.application.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            flags,
            Some(spec.environment.as_ptr().cast::<c_void>()),
            PCWSTR(spec.directory.as_ptr()),
            (&raw const startup).cast::<STARTUPINFOW>(),
            &mut information,
        )
    }
    .map_err(os_error)?;
    // SAFETY: `CreateProcessW` succeeded, so both handles are valid, open
    // handles that nothing else owns. Dropping them closes them; the child
    // keeps running.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(information.hProcess.0),
            OwnedHandle::from_raw_handle(information.hThread.0),
        )
    };
    drop(thread);
    Ok((information.dwProcessId, process))
}
