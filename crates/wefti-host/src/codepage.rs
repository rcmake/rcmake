//! Queries for the code pages of the Windows host.
//!
//! Each query runs a child process through [`Host::run_bounded`], so a [`crate::PureHost`]
//! command handler can give the answer in tests. The queries do not cache: a script can
//! run `chcp` to change the console code page while CMake runs.

use core::time::Duration;

use crate::{CommandSpec, Host, Input, Output, ProcessResult, RunRequest};

/// Return the console output code page that `cmd /d /c chcp` reports, for example `437`.
///
/// This is the code page of `GetConsoleOutputCP`, which console programs such as
/// `cl /showIncludes` use for their output. The result is `None` when `chcp` does not run
/// or prints no number.
#[must_use]
pub fn console_output_code_page(host: &dyn Host) -> Option<u32> {
    let args = vec!["/d".into(), "/c".into(), "chcp".into()];
    query(host, "cmd", args, Duration::from_secs(5))
}

/// Return the OEM code page of the current Windows culture, for example `437`.
///
/// The result is `None` when PowerShell does not run or prints no number.
#[must_use]
pub fn oem_code_page(host: &dyn Host) -> Option<u32> {
    culture_code_page(host, "OEMCodePage")
}

/// Return the ANSI code page of the current Windows culture, for example `1252`.
///
/// The result is `None` when PowerShell does not run or prints no number.
#[must_use]
pub fn ansi_code_page(host: &dyn Host) -> Option<u32> {
    culture_code_page(host, "ANSICodePage")
}

fn culture_code_page(host: &dyn Host, property: &str) -> Option<u32> {
    let script = format!("[System.Globalization.CultureInfo]::CurrentCulture.TextInfo.{property}");
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script.into(),
    ];
    query(host, "powershell.exe", args, Duration::from_secs(10))
}

fn query(
    host: &dyn Host,
    program: &str,
    args: Vec<crate::BString>,
    timeout: Duration,
) -> Option<u32> {
    let output = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.into(),
                    args,
                }],
                cwd: host.initial_cwd(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Null,
                timeout: Some(timeout),
                tee: false,
                default_error_mode: false,
            },
            4096,
        )
        .ok()?;
    if output.results != [ProcessResult::Exited(0)] {
        return None;
    }
    last_number(&output.stdout)
}

/// Parse the last run of ASCII digits, because localized `chcp` text precedes the number.
fn last_number(bytes: &[u8]) -> Option<u32> {
    let end = bytes.iter().rposition(u8::is_ascii_digit)? + 1;
    let start = bytes
        .get(..end)?
        .iter()
        .rposition(|byte| !byte.is_ascii_digit())
        .map_or(0, |pos| pos + 1);
    std::str::from_utf8(bytes.get(start..end)?)
        .ok()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{console_output_code_page, last_number};
    use crate::{BString, CommandSpec, HostResult, ProcessResult, PureHost, RunOutput};

    #[test]
    fn parses_the_last_number_of_localized_chcp_output() {
        assert_eq!(last_number(b"Active code page: 437\r\n"), Some(437));
        assert_eq!(last_number(b"Aktive Codepage: 54936.\r\n"), Some(54936));
        assert_eq!(last_number(b"no number\r\n"), None);
    }

    #[test]
    fn console_output_code_page_runs_chcp_on_each_call() -> HostResult<()> {
        let host = PureHost::default();
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        host.set_command_handler(move |_, request, _| {
            let chcp = [CommandSpec {
                program: "cmd".into(),
                args: ["/d", "/c", "chcp"].map(BString::from).to_vec(),
            }];
            if request.pipeline != chcp {
                return Ok(RunOutput::default());
            }
            let page = [437, 932][usize::from(counter.fetch_add(1, Ordering::SeqCst) > 0)];
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: format!("Active code page: {page}\r\n").into_bytes(),
                ..RunOutput::default()
            })
        })?;
        assert_eq!(console_output_code_page(&host), Some(437));
        assert_eq!(console_output_code_page(&host), Some(932));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
