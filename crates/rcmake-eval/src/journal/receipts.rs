// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeSet;
use std::sync::Mutex;

use super::JournalDigest;

pub(super) const MAX_RECEIPTS: usize = 64;

#[derive(Default)]
struct Receipts {
    previous: BTreeSet<JournalDigest>,
    current: BTreeSet<JournalDigest>,
}

/// Bounded confirmations for inputs that a configure service verifies directly.
///
/// A receipt confirms a previous observation. The service must independently
/// verify every input and determine the expected result before reuse.
#[derive(Default)]
pub struct ReplayReceipts(Mutex<Receipts>);

impl ReplayReceipts {
    /// Check for a matching confirmation from the previous successful configure.
    #[must_use]
    pub fn contains(&self, digest: JournalDigest) -> bool {
        self.0
            .lock()
            .is_ok_and(|receipts| receipts.previous.contains(&digest))
    }

    /// Retain a confirmation that the current configure verified.
    pub fn record(&self, digest: JournalDigest) {
        if let Ok(mut receipts) = self.0.lock()
            && receipts.current.len() < MAX_RECEIPTS
        {
            receipts.current.insert(digest);
        }
    }

    pub(super) fn restore(&self, previous: &[JournalDigest]) {
        if let Ok(mut receipts) = self.0.lock() {
            receipts.previous.clear();
            receipts.current.clear();
            if previous.len() <= MAX_RECEIPTS {
                receipts.previous.extend(previous);
            }
        }
    }

    pub(super) fn saved(&self) -> Vec<JournalDigest> {
        self.0.lock().map_or_else(
            |_| Vec::new(),
            |receipts| receipts.current.iter().copied().collect(),
        )
    }
}

/// Largest standard output plus standard error that a [`ProcessReceipt`] keeps.
pub const MAX_PROCESS_RECEIPT_BYTES: usize = 64 * 1024;

/// The certified result of one process query, or a record that certification failed.
///
/// A configure service certifies a process query with two runs of the same
/// request: one run under a deny-by-default sandbox, and one live run. A
/// receipt replaces later runs only while every input that the service stamped
/// still matches. The service keeps the stamps beside the receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessReceipt {
    /// Both runs exited with status 0 and wrote the same bytes.
    Certified {
        /// Standard output of the process.
        stdout: Vec<u8>,
        /// Standard error of the process. Empty if the request discards it or
        /// sends it to standard output.
        stderr: Vec<u8>,
    },
    /// The two runs disagreed, one failed, or the sandbox stopped the process.
    ///
    /// Run the process live and record nothing for these exact inputs.
    Declined,
}

impl ProcessReceipt {
    /// Compare a sandboxed run with a live run of the same request.
    ///
    /// Return [`ProcessReceipt::Certified`] only if both runs exited with
    /// status 0, both wrote the same standard output and standard error, the
    /// output fits in [`MAX_PROCESS_RECEIPT_BYTES`], and the output contains
    /// none of the `forbidden` byte strings. A caller uses `forbidden` for text
    /// that changes between configure runs, such as a temporary directory name.
    #[must_use]
    pub fn certify(
        sandboxed: &rcmake_host::RunOutput,
        live: &rcmake_host::RunOutput,
        forbidden: &[&[u8]],
    ) -> Self {
        let success = [rcmake_host::ProcessResult::Exited(0)];
        let same = sandboxed.results == success
            && live.results == success
            && sandboxed.stdout == live.stdout
            && sandboxed.stderr == live.stderr;
        let size = live.stdout.len().saturating_add(live.stderr.len());
        let contains = |haystack: &[u8], needle: &[u8]| {
            !needle.is_empty()
                && haystack
                    .windows(needle.len())
                    .any(|window| window == needle)
        };
        let stable = forbidden
            .iter()
            .all(|text| !contains(&live.stdout, text) && !contains(&live.stderr, text));
        if same && stable && size <= MAX_PROCESS_RECEIPT_BYTES {
            Self::Certified {
                stdout: live.stdout.clone(),
                stderr: live.stderr.clone(),
            }
        } else {
            Self::Declined
        }
    }

    /// Return the process result that a certified receipt replaces, or `None`
    /// for a declined receipt.
    #[must_use]
    pub fn replay(&self) -> Option<rcmake_host::RunOutput> {
        match self {
            Self::Certified { stdout, stderr } => Some(rcmake_host::RunOutput {
                results: vec![rcmake_host::ProcessResult::Exited(0)],
                stdout: stdout.clone(),
                stderr: stderr.clone(),
            }),
            Self::Declined => None,
        }
    }
}

impl rcmake_json::ToJson for ProcessReceipt {
    fn to_json(&self) -> rcmake_json::Value {
        use rcmake_json::Value;
        match self {
            Self::Certified { stdout, stderr } => Value::object_from([
                ("outcome", Value::string("certified")),
                ("stdout", Value::string(hex_encode(stdout))),
                ("stderr", Value::string(hex_encode(stderr))),
            ]),
            Self::Declined => Value::object_from([("outcome", Value::string("declined"))]),
        }
    }
}

impl rcmake_json::FromJson for ProcessReceipt {
    fn from_json(value: &rcmake_json::Value) -> Result<Self, rcmake_json::FieldError> {
        use rcmake_json::{FieldError, deny_unknown, object, req_value, str};
        let obj = object(value)?;
        let bytes = |key: &str| -> Result<Vec<u8>, FieldError> {
            let text = str(req_value(obj, key)?).map_err(|error| error.in_field(key))?;
            // Check the size before decoding, so a damaged record allocates nothing large.
            if text.len() > MAX_PROCESS_RECEIPT_BYTES.saturating_mul(2) {
                return Err(FieldError::invalid("receipt output is too large").in_field(key));
            }
            hex_decode(text)
                .ok_or_else(|| FieldError::invalid("invalid receipt output").in_field(key))
        };
        match str(req_value(obj, "outcome")?)? {
            "certified" => {
                deny_unknown(obj, &["outcome", "stdout", "stderr"])?;
                let stdout = bytes("stdout")?;
                let stderr = bytes("stderr")?;
                if stdout.len().saturating_add(stderr.len()) > MAX_PROCESS_RECEIPT_BYTES {
                    return Err(FieldError::invalid("receipt output is too large"));
                }
                Ok(Self::Certified { stdout, stderr })
            }
            "declined" => {
                deny_unknown(obj, &["outcome"])?;
                Ok(Self::Declined)
            }
            other => Err(
                FieldError::invalid(format!("unknown receipt outcome '{other}'"))
                    .in_field("outcome"),
            ),
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        for nibble in [byte >> 4, byte & 0x0f] {
            text.push(char::from(
                DIGITS.get(usize::from(nibble)).copied().unwrap_or(b'0'),
            ));
        }
    }
    text
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let value = |digit: u8| {
        char::from(digit)
            .to_digit(16)
            .and_then(|v| u8::try_from(v).ok())
            .filter(|_| !digit.is_ascii_uppercase())
    };
    pairs
        .iter()
        .map(|[high, low]| Some((value(*high)? << 4) | value(*low)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use rcmake_host::{HostError, ProcessResult, RunOutput};
    use rcmake_json::{FromJson, ToJson, Value};

    use super::{MAX_PROCESS_RECEIPT_BYTES, ProcessReceipt};

    fn output(results: Vec<ProcessResult>, stdout: &[u8], stderr: &[u8]) -> RunOutput {
        RunOutput {
            results,
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    #[test]
    fn certification_needs_two_equal_successful_runs() {
        let ok = output(vec![ProcessResult::Exited(0)], b"3.14.6", b"note\n");
        assert_eq!(
            ProcessReceipt::certify(&ok, &ok, &[]),
            ProcessReceipt::Certified {
                stdout: b"3.14.6".to_vec(),
                stderr: b"note\n".to_vec(),
            }
        );
        // The sandbox stopped the process.
        let killed = output(vec![ProcessResult::Signaled(9)], b"", b"");
        assert_eq!(
            ProcessReceipt::certify(&killed, &ok, &[]),
            ProcessReceipt::Declined
        );
        // A child process failed under the sandbox and the script hid the failure.
        let masked = output(vec![ProcessResult::Exited(0)], b"arm-apple-darwin", b"");
        let live = output(vec![ProcessResult::Exited(0)], b"arm64-apple-darwin", b"");
        assert_eq!(
            ProcessReceipt::certify(&masked, &live, &[]),
            ProcessReceipt::Declined
        );
        // A failed live run is never certified, even if the sandboxed run agrees.
        let failed = output(vec![ProcessResult::Exited(1)], b"", b"error");
        assert_eq!(
            ProcessReceipt::certify(&failed, &failed, &[]),
            ProcessReceipt::Declined
        );
        let spawn = output(
            vec![ProcessResult::SpawnFailed(HostError::from_io(
                std::io::Error::from(std::io::ErrorKind::NotFound),
                None,
            ))],
            b"",
            b"",
        );
        assert_eq!(
            ProcessReceipt::certify(&spawn, &spawn, &[]),
            ProcessReceipt::Declined
        );
    }

    #[test]
    fn certification_refuses_forbidden_text_and_large_output() {
        let path = output(
            vec![ProcessResult::Exited(0)],
            b"/build/CMakeFiles/CMakeScratch/TryCompile-ab12cd/cmTC_1",
            b"",
        );
        assert_eq!(
            ProcessReceipt::certify(&path, &path, &[b"TryCompile-ab12cd"]),
            ProcessReceipt::Declined
        );
        assert!(matches!(
            ProcessReceipt::certify(&path, &path, &[b"TryCompile-zz99zz", b""]),
            ProcessReceipt::Certified { .. }
        ));
        let large = output(
            vec![ProcessResult::Exited(0)],
            &vec![b'x'; MAX_PROCESS_RECEIPT_BYTES + 1],
            b"",
        );
        assert_eq!(
            ProcessReceipt::certify(&large, &large, &[]),
            ProcessReceipt::Declined
        );
    }

    #[test]
    fn receipts_round_trip_and_reject_damaged_records() -> Result<(), rcmake_json::FieldError> {
        for receipt in [
            ProcessReceipt::Certified {
                stdout: vec![0, 1, 0xfe, 0xff, b'\n'],
                stderr: b"warning".to_vec(),
            },
            ProcessReceipt::Declined,
        ] {
            assert_eq!(ProcessReceipt::from_json(&receipt.to_json())?, receipt);
        }
        let certified = ProcessReceipt::Certified {
            stdout: b"ok".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(
            certified.replay(),
            Some(output(vec![ProcessResult::Exited(0)], b"ok", b""))
        );
        assert_eq!(ProcessReceipt::Declined.replay(), None);
        for damaged in [
            Value::object_from([("outcome", Value::string("certified"))]),
            Value::object_from([
                ("outcome", Value::string("certified")),
                ("stdout", Value::string("0g")),
                ("stderr", Value::string("")),
            ]),
            Value::object_from([
                ("outcome", Value::string("certified")),
                ("stdout", Value::string("ABCD")),
                ("stderr", Value::string("")),
            ]),
            Value::object_from([
                ("outcome", Value::string("declined")),
                ("stdout", Value::string("")),
            ]),
            Value::object_from([("outcome", Value::string("replayed"))]),
            Value::object_from([
                ("outcome", Value::string("certified")),
                (
                    "stdout",
                    Value::string("00".repeat(MAX_PROCESS_RECEIPT_BYTES + 1)),
                ),
                ("stderr", Value::string("")),
            ]),
            Value::object_from([
                ("outcome", Value::string("certified")),
                (
                    "stdout",
                    Value::string("0".repeat(MAX_PROCESS_RECEIPT_BYTES * 2 + 1)),
                ),
                ("stderr", Value::string("")),
            ]),
        ] {
            assert!(ProcessReceipt::from_json(&damaged).is_err());
        }
        Ok(())
    }
}
