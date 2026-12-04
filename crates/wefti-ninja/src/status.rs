// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt::Write as _;
use std::time::Duration;

use wefti_host::{Host, Stream};

pub(crate) const BUFFER_LIMIT: usize = 32 * 1024 * 1024;

pub(crate) struct Status<'a> {
    host: &'a dyn Host,
    template: String,
    terminal: bool,
    width: usize,
    origin: Duration,
    pub(crate) total: usize,
    pub(crate) started: usize,
    finished: usize,
    running: usize,
    console: bool,
    live: bool,
    buffered: Vec<u8>,
    overflow: bool,
}

impl<'a> Status<'a> {
    pub(crate) fn new(host: &'a dyn Host, origin: Duration) -> Self {
        let terminal = host.is_terminal(Stream::Stdout)
            && !host
                .env_get(b"TERM")
                .is_some_and(|term| term.as_slice() == b"dumb");
        let template = host.env_get(b"NINJA_STATUS").map_or_else(
            || "[%f/%t] ".into(),
            |value| String::from_utf8_lossy(value.as_slice()).into_owned(),
        );
        Self {
            host,
            template,
            terminal,
            width: host.terminal_width(Stream::Stdout).unwrap_or(80),
            origin,
            total: 0,
            started: 0,
            finished: 0,
            running: 0,
            console: false,
            live: false,
            buffered: Vec::new(),
            overflow: false,
        }
    }

    fn prefix(&self) -> String {
        let mut output = String::new();
        let mut chars = self.template.chars();
        while let Some(character) = chars.next() {
            if character != '%' {
                output.push(character);
                continue;
            }
            match chars.next() {
                Some('f') => {
                    let _ = write!(output, "{}", self.finished);
                }
                Some('t') => {
                    let _ = write!(output, "{}", self.total);
                }
                Some('r') => {
                    let _ = write!(output, "{}", self.running);
                }
                Some('u') => {
                    let _ = write!(output, "{}", self.total.saturating_sub(self.started));
                }
                Some('e') => {
                    let elapsed = self.host.monotonic().saturating_sub(self.origin);
                    let _ = write!(output, "{:.3}", elapsed.as_secs_f64());
                }
                Some('p') => {
                    let percent = self
                        .finished
                        .saturating_mul(100)
                        .checked_div(self.total)
                        .unwrap_or(0);
                    let _ = write!(output, "{percent:3}%");
                }
                Some('%') => output.push('%'),
                Some(other) => {
                    output.push('%');
                    output.push(other);
                }
                None => output.push('%'),
            }
        }
        output
    }

    pub(crate) fn start(&mut self, label: &str, console: bool) {
        self.started += 1;
        self.running += 1;
        self.total = self.total.max(self.started);
        if console {
            self.line(label, false);
            self.console = true;
        } else if self.terminal && !self.console {
            self.line(label, true);
        }
    }

    pub(crate) fn finish(&mut self, label: &str, console: bool, output: &[u8]) {
        self.running -= 1;
        self.finished += 1;
        if console {
            self.console = false;
            self.flush_buffered();
        } else {
            self.line(label, self.terminal && output.is_empty());
        }
        if !output.is_empty() {
            self.emit(output);
        }
    }

    fn line(&mut self, label: &str, live: bool) {
        let mut line = self.prefix();
        line.push_str(label);
        if live && !self.console {
            let length = line.chars().count();
            let line = if length > self.width {
                let mut short = line
                    .chars()
                    .take(self.width.saturating_sub(1))
                    .collect::<String>();
                if self.width > 0 {
                    short.push('…');
                }
                short
            } else {
                line
            };
            self.host
                .write_out(Stream::Stdout, format!("\r{line}\x1b[K").as_bytes());
            self.live = true;
        } else {
            line.push('\n');
            self.emit(line.as_bytes());
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        if self.console {
            if !self.overflow {
                let left = BUFFER_LIMIT.saturating_sub(self.buffered.len());
                if let Some(bytes) = bytes.get(..left.min(bytes.len())) {
                    self.buffered.extend_from_slice(bytes);
                }
                self.overflow = bytes.len() > left;
            }
        } else {
            if self.live {
                self.host.write_out(Stream::Stdout, b"\r\x1b[K");
                self.live = false;
            }
            self.host.write_out(Stream::Stdout, bytes);
        }
    }

    fn flush_buffered(&mut self) {
        if !self.buffered.is_empty() {
            let output = std::mem::take(&mut self.buffered);
            self.emit(&output);
        }
        if std::mem::take(&mut self.overflow) {
            self.emit(b"\nninja: warning: The console output buffer reached its size limit.\n");
        }
    }

    pub(crate) fn end(&mut self) {
        if self.live {
            self.host.write_out(Stream::Stdout, b"\n");
            self.live = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn expands_status_variables_in_plain_output() {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.env_set(b"NINJA_STATUS", Some(b"%f/%t %r %u %e %p %% "));
        let mut status = Status::new(&host, Duration::ZERO);
        status.total = 2;
        status.start("Compile a", false);
        status.finish("Compile a", false, b"");
        assert_eq!(
            host.stream_bytes(Stream::Stdout).as_slice(),
            b"1/2 0 1 0.000  50% % Compile a\n"
        );
    }
}
