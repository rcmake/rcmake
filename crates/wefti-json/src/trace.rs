// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared Chrome Trace Event Format (`ph: "X"` / `"M"`) serialization helpers.
//!
//! Used by both configure profiling (`wefti --profile`) and build execution
//! profiling (`wefti build --profile`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::time::Duration;

use wefti_base::BString;

use crate::{Value, write_compact};

/// A single Chrome Trace complete (`"X"`) event.
#[derive(Clone, Debug)]
pub struct CompleteEvent {
    /// Event display name.
    pub name: BString,
    /// Event category string.
    pub category: &'static str,
    /// Process identifier.
    pub pid: u32,
    /// Thread or worker lane identifier.
    pub tid: u32,
    /// Start offset from trace origin.
    pub start: Duration,
    /// Inclusive event duration.
    pub elapsed: Duration,
    /// Structured event arguments.
    pub args: BTreeMap<BString, Value>,
}

/// Format a [`Duration`] as decimal microseconds with nanosecond precision (`us.nnn`).
pub fn write_micros(out: &mut Vec<u8>, duration: Duration) {
    let _ = write!(
        out,
        "{}.{:03}",
        duration.as_micros(),
        duration.as_nanos() % 1000
    );
}

/// Encode a single [`CompleteEvent`] as a compact Chrome Trace JSON object.
#[must_use]
pub fn encode_complete_event(event: &CompleteEvent) -> Vec<u8> {
    let value = Value::object_from([
        ("args", Value::Object(event.args.clone())),
        ("cat", Value::string(event.category)),
        ("name", Value::String(event.name.clone())),
        ("ph", Value::string("X")),
        ("pid", Value::UInt(u64::from(event.pid))),
        ("tid", Value::UInt(u64::from(event.tid))),
    ]);
    let mut bytes = Vec::from(write_compact(&value));
    let _ = bytes.pop();
    bytes.extend_from_slice(b",\"dur\":");
    write_micros(&mut bytes, event.elapsed);
    bytes.extend_from_slice(b",\"ts\":");
    write_micros(&mut bytes, event.start);
    bytes.push(b'}');
    bytes
}

/// Append one pre-encoded JSON event object to an open Chrome Trace array buffer.
pub fn append_event(out: &mut Vec<u8>, event: &[u8]) {
    if out.len() > 1 {
        out.extend_from_slice(b",\n");
    }
    out.extend_from_slice(event);
}

/// Render a bounded Chrome Trace JSON array from `events`, returning `(bytes, omitted)`.
#[must_use]
pub fn render_complete_events(
    events: &[CompleteEvent],
    limit: usize,
    reserve_tail: usize,
) -> (Vec<u8>, usize) {
    let mut out = vec![b'['];
    let mut emitted = 0usize;
    for event in events {
        let encoded = encode_complete_event(event);
        if out
            .len()
            .saturating_add(encoded.len())
            .saturating_add(reserve_tail)
            .saturating_add(4)
            > limit
        {
            break;
        }
        append_event(&mut out, &encoded);
        emitted += 1;
    }
    let omitted = events.len().saturating_sub(emitted);
    out.extend_from_slice(b"]\n");
    (out, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReadOptions, parse};

    #[test]
    fn encodes_fractional_microseconds_and_respects_limit() -> Result<(), Box<dyn std::error::Error>>
    {
        let ev = CompleteEvent {
            name: "compile a.cpp".into(),
            category: "build",
            pid: 42,
            tid: 1,
            start: Duration::from_nanos(1_500_250),
            elapsed: Duration::from_nanos(2_750_005),
            args: BTreeMap::from([(BString::from("rule"), Value::string("CXX_COMPILER"))]),
        };
        let (bytes, omitted) = render_complete_events(&[ev.clone(), ev], 1024, 0);
        assert_eq!(omitted, 0);
        let parsed = parse(&bytes, &ReadOptions::default())?;
        let arr = parsed.as_array().ok_or("expected array")?;
        assert_eq!(arr.len(), 2);
        let text = String::from_utf8(bytes)?;
        assert!(text.contains("\"ts\":1500.250"), "{text}");
        assert!(text.contains("\"dur\":2750.005"), "{text}");
        Ok(())
    }
}
