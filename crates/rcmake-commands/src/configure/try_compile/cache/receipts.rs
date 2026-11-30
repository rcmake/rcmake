// SPDX-License-Identifier: MIT OR Apache-2.0

//! Certified receipts for process queries that run without side effects.
//!
//! A receipt replaces a later run of the same request while every stamped input
//! still matches. On a miss, the request runs twice: once under a deny-by-default
//! Seatbelt profile and once live. The live result is the result of the command,
//! so a miss always behaves like CMake. The store keeps a certified receipt only
//! if both runs exited with status 0 and wrote the same bytes. Otherwise it keeps
//! a declined receipt, so later runs with the same inputs skip the sandboxed run.
//!
//! Receipts are active only in the native probe cache modes `ReadWrite` and
//! `ReadOnly`, and only on a host that can run processes. Compatibility personas
//! and verify mode always run live.
//!
//! Configure replay never replays the result of a receipt. Only `execute_process`
//! and the run step of `try_run` use receipts, and neither command has a replay
//! contract (`Registry::mark_replay_commands`), so a listfile that runs one of
//! them is evaluated again in each configure, and each use of a receipt checks
//! its stamps again.

use std::sync::Arc;

use rcmake_eval::Cx;
use rcmake_eval::journal::{MAX_PROCESS_RECEIPT_BYTES, ProcessReceipt};
use rcmake_host::sandbox::{SandboxAvailability, SeatbeltProfile, availability};
use rcmake_host::{Host, HostResult, RunOutput, RunRequest};
use rcmake_store::{
    Digest, Domain, Entry, InputStamp, PublishOutcome, StoreMode, Trace, VerifyOutcome,
};

use super::super::active::ProbeRuntime;

/// Longest run of the certifying sandboxed process. A request that runs longer
/// gets a declined receipt, so it costs at most this much extra time once.
const SANDBOX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The inputs that certify one process query.
pub(in crate::configure) struct ReceiptPlan {
    /// Inputs that must still match before a receipt replaces a run.
    pub(in crate::configure) stamps: Trace,
    /// Inputs that the key already binds. They must match before the
    /// certifying runs and again after them, so that a change during the runs
    /// stores no receipt. The store does not keep them.
    pub(in crate::configure) checks: Trace,
    /// The sandbox for the certifying run.
    pub(in crate::configure) profile: SeatbeltProfile,
    /// Text that must not appear in the output, because it changes between runs.
    pub(in crate::configure) forbidden: Vec<Vec<u8>>,
}

/// How a receipted request ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::configure) enum ReceiptUse {
    /// A certified receipt replaced the run. No process started.
    Replayed,
    /// A declined receipt matched. The request ran live only.
    Declined,
    /// No receipt matched. The request ran live and under the sandbox, and the
    /// store kept the result of the comparison.
    Recorded,
    /// No receipt matched and none was recorded.
    Live,
}

/// Return `true` if receipts are active: the configure host can run processes,
/// the native probe cache reads or writes entries, and the host has the Seatbelt
/// sandbox.
///
/// A caller checks this first, so an inactive configure does no receipt work.
/// A host that refuses processes, such as `NoProcessHost`, never starts the
/// sandbox launcher and never replays a receipt.
pub(in crate::configure) fn active(cx: &Cx<'_>) -> bool {
    cx.host().supports_process_execution()
        && cx
            .session_data::<Arc<ProbeRuntime>>()
            .is_some_and(|runtime| {
                matches!(
                    runtime.store_config().mode,
                    StoreMode::ReadWrite | StoreMode::ReadOnly
                ) && availability(runtime.live_host().as_ref()) != SandboxAvailability::Unavailable
            })
}

/// Return the content digest of the file at `path` through the session memo.
pub(in crate::configure) fn content_digest(cx: &Cx<'_>, path: &std::path::Path) -> Option<Digest> {
    let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
    runtime
        .trace_memo()
        .file_digest(runtime.live_host().as_ref(), path)
        .ok()
}

/// Run `request` through the receipt store of the native probe cache.
///
/// `key` identifies the request: its program, arguments, environment, working
/// directory, output modes, and operating system build. `plan` gives the stamps
/// and the sandbox profile. It runs only on a miss. `live` runs the request as
/// the caller would run it without receipts, and gives the result that the
/// caller returns.
///
/// Return `None` if receipts are not active, so the caller runs the request in
/// its usual way. Receipts are not active outside the native probe cache, in
/// verify mode, and on a host without the Seatbelt sandbox.
pub(in crate::configure) fn run(
    cx: &Cx<'_>,
    key: Digest,
    request: &RunRequest,
    plan: impl FnOnce(&dyn Host) -> Option<ReceiptPlan>,
    live: &mut dyn FnMut() -> HostResult<RunOutput>,
) -> Option<(HostResult<RunOutput>, ReceiptUse)> {
    if !cx.host().supports_process_execution() {
        return None;
    }
    let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
    let config = runtime.store_config().clone();
    if !matches!(config.mode, StoreMode::ReadWrite | StoreMode::ReadOnly) {
        return None;
    }
    let host = runtime.live_host().as_ref();
    // A host without the sandbox never records a receipt, so it runs as before.
    let SandboxAvailability::Available(launcher) = availability(host) else {
        return None;
    };
    let cache = runtime.probe_cache();
    let found = cache
        .with_store(host, config.clone(), |store| {
            store.get_entry::<ProcessReceipt>(Domain::ConfigureV1, key)
        })
        .ok()
        .and_then(Result::ok)
        .flatten();
    match found.map(|entry| entry.payload) {
        Some(ProcessReceipt::Declined) => return Some((live(), ReceiptUse::Declined)),
        Some(certified) => {
            if let Some(output) = certified.replay() {
                return Some((Ok(output), ReceiptUse::Replayed));
            }
        }
        None => {}
    }
    if config.mode != StoreMode::ReadWrite {
        return Some((live(), ReceiptUse::Live));
    }
    let Some(plan) = plan(host) else {
        return Some((live(), ReceiptUse::Live));
    };
    let Some(mut wrapped) = plan.profile.wrap(&launcher, request) else {
        return Some((live(), ReceiptUse::Live));
    };
    wrapped.timeout = Some(
        request
            .timeout
            .map_or(SANDBOX_TIMEOUT, |limit| limit.min(SANDBOX_TIMEOUT)),
    );
    let unchanged = |plan: &ReceiptPlan| {
        rcmake_store::verify_trace(host, &plan.checks) == VerifyOutcome::Hit
            && rcmake_store::verify_trace(host, &plan.stamps) == VerifyOutcome::Hit
    };
    if !unchanged(&plan) {
        return Some((live(), ReceiptUse::Live));
    }
    // An error, such as output above the limit, cannot certify anything.
    let sandboxed = host
        .run_bounded(&wrapped, MAX_PROCESS_RECEIPT_BYTES.saturating_add(1))
        .unwrap_or_default();
    let output = live();
    let Ok(result) = &output else {
        return Some((output, ReceiptUse::Live));
    };
    // An input that changed during the runs makes both results unreliable.
    if !unchanged(&plan) {
        return Some((output, ReceiptUse::Live));
    }
    let forbidden: Vec<&[u8]> = plan.forbidden.iter().map(Vec::as_slice).collect();
    let entry = Entry {
        trace: plan.stamps,
        blobs: Vec::new(),
        payload: ProcessReceipt::certify(&sandboxed, result, &forbidden),
    };
    let stored = cache.with_store(host, config, |store| {
        store.put_entry(Domain::ConfigureV1, key, &entry)
    });
    let used = if matches!(
        stored,
        Ok(Ok(
            PublishOutcome::Published | PublishOutcome::AlreadyPresent
        ))
    ) {
        ReceiptUse::Recorded
    } else {
        ReceiptUse::Live
    };
    Some((output, used))
}

/// Return the digest of an exact environment, in its order.
pub(in crate::configure) fn environment_digest(
    env: &[(rcmake_base::BString, rcmake_base::BString)],
) -> Digest {
    let mut key = rcmake_store::KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"process receipt environment v1");
    for (name, value) in env {
        key.field(1, name);
        key.field(2, value);
    }
    key.finish()
}

/// Return the key field for the timeout of a request.
///
/// The first byte tells an absent timeout (`0`) from a present one (`1`), so no
/// timeout and a zero timeout give different keys. The present form adds the
/// timeout in nanoseconds.
pub(in crate::configure) fn timeout_field(timeout: Option<std::time::Duration>) -> Vec<u8> {
    match timeout {
        None => vec![0],
        Some(limit) => {
            let mut field = vec![1];
            field.extend_from_slice(&limit.as_nanos().to_le_bytes());
            field
        }
    }
}

/// Add the operating system build to a receipt key.
pub(in crate::configure) fn add_system(key: &mut rcmake_store::KeyHasher, host: &dyn Host) {
    let system = host.system();
    key.field(900, &system.sysname);
    key.field(901, &system.release);
    key.field(902, &system.version);
    key.field(903, &system.machine);
}

/// Return a stamp for the file at `path`: its content digest, or its absence.
///
/// Return `None` for a path that exists but is not a readable regular file.
pub(in crate::configure) fn file_or_missing(
    host: &dyn Host,
    path: &std::path::Path,
) -> Option<InputStamp> {
    match host.metadata(path, rcmake_host::Follow::Yes) {
        Ok(metadata) if metadata.kind == rcmake_host::FileKind::File => {
            Some(InputStamp::FileHash {
                path: path.to_path_buf(),
                digest: rcmake_store::file_digest(host, path).ok()?,
            })
        }
        Ok(_) => None,
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Some(InputStamp::Missing {
            path: path.to_path_buf(),
        }),
        Err(_) => None,
    }
}

/// Return a stamp for the entries of the directory at `path`, or its absence.
pub(in crate::configure) fn entries_or_missing(
    host: &dyn Host,
    path: &std::path::Path,
) -> Option<InputStamp> {
    match host.metadata(path, rcmake_host::Follow::Yes) {
        Ok(metadata) if metadata.kind == rcmake_host::FileKind::Dir => {
            Some(InputStamp::DirEntries {
                path: path.to_path_buf(),
                digest: rcmake_store::directory_digest(host, path).ok()?,
            })
        }
        Ok(_) => None,
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Some(InputStamp::Missing {
            path: path.to_path_buf(),
        }),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::timeout_field;

    #[test]
    fn timeout_fields_tell_no_timeout_from_a_zero_timeout() {
        assert_eq!(timeout_field(None), vec![0]);
        let zero = timeout_field(Some(Duration::ZERO));
        assert_ne!(zero, timeout_field(None));
        assert_eq!(zero.first(), Some(&1));
        // Nanoseconds, so timeouts that differ below one millisecond differ too.
        assert_ne!(
            timeout_field(Some(Duration::from_nanos(1))),
            timeout_field(Some(Duration::from_nanos(2)))
        );
    }
}
