// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use wefti_host::{Host, WriteMode};
use wefti_json::trace::{CompleteEvent, append_event, encode_complete_event};
use wefti_json::{ReadOptions, Value, parse, write_compact};

use crate::{NinjaError, read_optional};

const MAX_CLANG_TRACE: u64 = 16 * 1024 * 1024;
const MAX_TRACE: usize = 64 * 1024 * 1024;

pub(crate) struct Sample {
    pub(crate) start: Duration,
    pub(crate) elapsed: Duration,
    pub(crate) worker: u32,
    pub(crate) rule: String,
    pub(crate) output: String,
    pub(crate) label: String,
    pub(crate) code: i32,
    pub(crate) previous: Option<usize>,
    pub(crate) weight: Duration,
}

#[derive(Default)]
pub(crate) struct Trace {
    samples: Vec<Sample>,
}

impl Trace {
    pub(crate) fn weight(&self, sample: Option<usize>) -> Duration {
        sample
            .and_then(|id| self.samples.get(id))
            .map_or(Duration::ZERO, |sample| sample.weight)
    }

    pub(crate) fn push(&mut self, mut sample: Sample) -> usize {
        sample.weight = self.weight(sample.previous).saturating_add(sample.elapsed);
        let id = self.samples.len();
        self.samples.push(sample);
        id
    }

    pub(crate) fn write(
        &self,
        host: &dyn Host,
        build: &Path,
        output: &Path,
    ) -> Result<(), NinjaError> {
        let pid = host.system().pid;
        let mut bytes = vec![b'['];
        let mut omitted = 0;
        for sample in &self.samples {
            let event = CompleteEvent {
                name: sample.label.as_str().into(),
                category: "build",
                pid,
                tid: sample.worker,
                start: sample.start,
                elapsed: sample.elapsed,
                args: BTreeMap::from([
                    ("output".into(), Value::string(sample.output.as_str())),
                    ("rule".into(), Value::string(sample.rule.as_str())),
                    ("exit_code".into(), Value::Int(i64::from(sample.code))),
                ]),
            };
            let event = encode_complete_event(&event);
            if bytes.len() + event.len() + 4 > MAX_TRACE {
                omitted += 1;
                continue;
            }
            append_event(&mut bytes, &event);
            if sample.code == 0 {
                merge_clang(host, &build.join(&sample.output), sample, pid, &mut bytes);
            }
        }
        bytes.extend_from_slice(b"]\n");
        host.create_dir_all(output)?;
        host.write(
            &output.join("build-trace.json"),
            &bytes,
            WriteMode::TruncateRegular,
        )?;
        host.write(
            &output.join("build-summary.txt"),
            self.summary(omitted).as_bytes(),
            WriteMode::TruncateRegular,
        )?;
        Ok(())
    }

    fn summary(&self, omitted: usize) -> String {
        let mut ranks = self.samples.iter().collect::<Vec<_>>();
        ranks.sort_by_key(|edge| std::cmp::Reverse(edge.elapsed));
        let mut text = String::from("Slowest edges\n");
        for sample in ranks.into_iter().take(20) {
            write_time(&mut text, sample.elapsed, &sample.output);
        }
        text.push_str("\nTime per rule\n");
        let mut totals = BTreeMap::new();
        for sample in &self.samples {
            *totals.entry(&sample.rule).or_insert(Duration::ZERO) += sample.elapsed;
        }
        for (rule, duration) in totals {
            write_time(&mut text, duration, rule);
        }
        text.push_str("\nCritical path\n");
        if let Some(mut sample) = self.samples.iter().max_by_key(|sample| sample.weight) {
            write_time(&mut text, sample.weight, "total");
            let mut path = vec![sample];
            while let Some(previous) = sample.previous.and_then(|index| self.samples.get(index)) {
                path.push(previous);
                sample = previous;
            }
            for sample in path.into_iter().rev() {
                write_time(&mut text, sample.elapsed, &sample.output);
            }
        }
        if omitted > 0 {
            let _ = writeln!(
                text,
                "\nThe trace size limit excluded {omitted} edge events."
            );
        }
        text
    }
}

fn write_time(output: &mut String, time: Duration, label: &str) {
    let _ = writeln!(output, "{:9.3} s  {label}", time.as_secs_f64());
}

fn merge_clang(host: &dyn Host, object: &Path, sample: &Sample, pid: u32, output: &mut Vec<u8>) {
    // Clang accepts a custom trace path. These are its usual object-adjacent paths.
    if !object
        .extension()
        .is_some_and(|ext| ext == "o" || ext == "obj")
    {
        return;
    }
    let mut appended = object.as_os_str().to_owned();
    appended.push(".json");
    let appended = std::path::PathBuf::from(appended);
    let replaced = object.with_extension("json");
    let Some(data) = [appended, replaced].iter().find_map(|candidate| {
        read_optional(host, candidate, MAX_CLANG_TRACE)
            .ok()
            .flatten()
    }) else {
        return;
    };
    let Ok(value) = parse(&data, &ReadOptions::default()) else {
        return;
    };
    let Some(events) = value.get("traceEvents").and_then(Value::as_array) else {
        return;
    };
    let offset = sample.start.as_secs_f64() * 1_000_000.0;
    let limit = sample.elapsed.as_secs_f64() * 1_000_000.0;
    for event in events {
        if event.get("ph").and_then(Value::as_str) != Some("X") {
            continue;
        }
        let (Some(start), Some(duration), Some(fields)) = (
            event.get("ts").and_then(number),
            event.get("dur").and_then(number),
            event.as_object(),
        ) else {
            continue;
        };
        if start < 0.0 || start > limit || duration < 0.0 {
            continue;
        }
        let mut adjusted = fields.clone();
        adjusted.insert("ts".into(), Value::Real(offset + start));
        adjusted.insert("dur".into(), Value::Real(duration.min(limit - start)));
        adjusted.insert("pid".into(), Value::UInt(u64::from(pid)));
        adjusted.insert("tid".into(), Value::UInt(u64::from(sample.worker)));
        let encoded = write_compact(&Value::Object(adjusted));
        if output.len() + encoded.len() + 4 > MAX_TRACE {
            break;
        }
        append_event(output, &encoded);
    }
}

fn number(value: &Value) -> Option<f64> {
    match *value {
        Value::Int(value) => Some(value as f64),
        Value::UInt(value) => Some(value as f64),
        Value::Real(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn merges_clang_trace_and_writes_critical_path() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        let dir = Path::new("/b");
        host.seed_file(
            &dir.join("a.json"),
            br#"{"traceEvents":[{"name":"Parse","ph":"X","ts":2,"dur":5}]}"#,
        )?;
        let mut trace = Trace::default();
        trace.push(Sample {
            start: Duration::from_micros(100),
            elapsed: Duration::from_micros(10),
            worker: 1,
            rule: "cc".into(),
            output: "a.o".into(),
            label: "Compile a".into(),
            code: 0,
            previous: None,
            weight: Duration::ZERO,
        });
        trace.write(&host, dir, dir)?;
        let bytes = read_optional(&host, &dir.join("build-trace.json"), 4096)?.unwrap_or_default();
        let json = parse(&bytes, &ReadOptions::default()).expect("valid trace JSON");
        let events = json.as_array().expect("trace array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].get("name").and_then(Value::as_str), Some("Parse"));
        assert_eq!(events[1].get("ts").and_then(number), Some(102.0));
        let bytes = read_optional(&host, &dir.join("build-summary.txt"), 4096)?.unwrap_or_default();
        assert!(String::from_utf8_lossy(&bytes).contains("Critical path"));
        Ok(())
    }
}
