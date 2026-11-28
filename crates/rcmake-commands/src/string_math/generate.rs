use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use jiff::{Timestamp, fmt::strtime, tz::TimeZone};
use rcmake_base::{ByteSlice, hash::HashAlgo};
use rcmake_eval::{CmdError, CmdResult, Cx, CxEnv};
use rcmake_expr::configure::{ConfigureOptions, configure as expand_template};
use rcmake_genex::{RandomState, bind_thread_random, shared_random_generate};

use super::{append, check_size, decimal_prefix, set};

pub(super) fn ascii(cx: &mut Cx<'_>, args: &[&[u8]]) -> CmdResult {
    let [codes @ .., out] = args else {
        return Err(CmdError::status("No output variable specified"));
    };
    if codes.is_empty() {
        return Err(CmdError::status("No output variable specified"));
    }
    check_size(cx, codes.len())?;
    let mut result = Vec::with_capacity(codes.len());
    for code in codes {
        let value = u8::try_from(decimal_prefix(code) as i32)
            .ok()
            .filter(|&value| value != 0)
            .ok_or_else(|| {
                CmdError::status(format!(
                    "Character with code {} does not exist.",
                    code.to_str_lossy()
                ))
            })?;
        result.push(value);
    }
    set(cx, out, result)
}

pub(super) fn configure(cx: &mut Cx<'_>, args: &[&[u8]]) -> CmdResult {
    let [input, out, flags @ ..] = args else {
        return Err(CmdError::status(if args.is_empty() {
            "No input string specified."
        } else {
            "No output variable specified."
        }));
    };
    let mut options = ConfigureOptions::default();
    for flag in flags {
        match *flag {
            b"@ONLY" => options.at_only = true,
            b"ESCAPE_QUOTES" => options.escape_quotes = true,
            _ => {
                return Err(CmdError::status(format!(
                    "Unrecognized argument \"{}\"",
                    flag.to_str_lossy()
                )));
            }
        }
    }
    let result = configure_text(cx, input, options)?;
    set(cx, out, result)
}

pub(crate) fn configure_text(
    cx: &mut Cx<'_>,
    input: &[u8],
    options: ConfigureOptions,
) -> Result<Vec<u8>, CmdError> {
    let mut result = Vec::new();
    // The shared file expander emits a newline and removes a final CR from each line.
    let mut env = CxEnv {
        line: Some(cx.current_line()),
        cx,
        warn_missing: true,
    };
    for line in input.split_inclusive(|&byte| byte == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let trimmed = body.strip_suffix(b"\r").unwrap_or(body);
        let expanded = expand_template(trimmed, &mut env, options)
            .map_err(|error| CmdError::status(error.message))?;
        append(
            env.cx,
            &mut result,
            expanded.strip_suffix(b"\n").unwrap_or(&expanded),
        )?;
        append(
            env.cx,
            &mut result,
            line.get(trimmed.len()..).unwrap_or_default(),
        )?;
        env.line = env.line.map(|line| line.saturating_add(1));
    }
    Ok(result)
}

#[derive(Default)]
struct SessionRandom(Arc<Mutex<RandomState>>);

pub(super) fn random(cx: &mut Cx<'_>, args: &[&[u8]]) -> CmdResult {
    let missing = || CmdError::status("sub-command RANDOM requires at least one argument.");
    let [options @ .., out] = args else {
        return Err(missing());
    };
    let mut length = 5;
    let mut alphabet = b"".as_slice();
    let mut seed = None;
    let mut options = options.iter().copied();
    while let Some(option) = options.next() {
        match option {
            b"LENGTH" => length = decimal_prefix(options.next().ok_or_else(missing)?) as i32,
            b"ALPHABET" => alphabet = options.next().ok_or_else(missing)?,
            b"RANDOM_SEED" => {
                seed = Some(decimal_prefix(options.next().ok_or_else(missing)?) as u32)
            }
            _ => {}
        }
    }
    if length <= 0 {
        return Err(CmdError::status(
            "sub-command RANDOM: Invoked with bad length..",
        ));
    }
    let length = length as usize;
    check_size(cx, length)?;
    let seed = seed.unwrap_or_else(|| {
        let now = cx.host().now();
        (now.secs as u32).rotate_left(11) ^ now.nanos
    });
    let result = if cx.host().system().sysname.as_slice() == b"PureOS" {
        let session = cx
            .session_data_mut_or_init::<SessionRandom>()
            .ok_or_else(|| CmdError::status("could not access random state."))?;
        let shared = Arc::clone(&session.0);
        // Bind the session-owned RNG onto this thread so subsequent `$<STRING:RANDOM>`
        // evaluations in the same PureHost session advance the exact same sequence.
        let _ = bind_thread_random(Some(Arc::clone(&shared)));
        let mut rng = shared.lock().unwrap_or_else(PoisonError::into_inner);
        rng.generate(seed, length, alphabet)
    } else {
        shared_random_generate(seed, length, alphabet)
    };
    set(cx, out, result)
}

pub(super) fn timestamp(cx: &mut Cx<'_>, args: &[&[u8]]) -> CmdResult {
    let (out, format, utc) = match args {
        [] => {
            return Err(CmdError::status(
                "sub-command TIMESTAMP requires at least one argument.",
            ));
        }
        [out] => (*out, b"".as_slice(), false),
        [out, b"UTC", ..] if args.len() <= 3 => (*out, b"".as_slice(), true),
        [out, format] => (*out, *format, false),
        [out, format, b"UTC"] => (*out, *format, true),
        [_, _, option] => {
            return Err(CmdError::status(format!(
                "TIMESTAMP sub-command does not recognize option {}.",
                option.to_str_lossy()
            )));
        }
        _ => {
            return Err(CmdError::status(
                "sub-command TIMESTAMP takes at most three arguments.",
            ));
        }
    };
    let format = if format.is_empty() {
        if utc {
            b"%Y-%m-%dT%H:%M:%SZ".as_slice()
        } else {
            b"%Y-%m-%dT%H:%M:%S".as_slice()
        }
    } else {
        format
    };
    let (secs, nanos) = if let Some(epoch) = cx
        .host()
        .env_get(b"SOURCE_DATE_EPOCH")
        .filter(|epoch| !epoch.is_empty())
    {
        let secs = rcmake_base::parse_source_date_epoch(&epoch).ok_or_else(|| {
            crate::exit_with_error(cx, 27, b"Cannot parse SOURCE_DATE_EPOCH as integer")
        })?;
        if secs == -1 {
            return set(cx, out, "");
        }
        (secs, 0)
    } else {
        let now = cx.host().now();
        (now.secs, now.nanos as i32)
    };
    let Ok(time) = Timestamp::new(secs, nanos) else {
        return set(cx, out, "");
    };
    let zone = if utc {
        TimeZone::UTC
    } else {
        cx.host().time_zone()
    };
    let zoned = time.to_zoned(zone);
    let mut output = Vec::new();
    let mut bytes = format.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            append(cx, &mut output, &[byte])?;
            continue;
        }
        match bytes.next() {
            Some(b'%') | None => append(cx, &mut output, b"%")?,
            Some(b'f') => append(cx, &mut output, format!("{:06}", nanos / 1000).as_bytes())?,
            Some(b's') => append(cx, &mut output, secs.to_string().as_bytes())?,
            Some(b'Z') if utc => append(cx, &mut output, b"GMT")?,
            Some(b'Z') => append(
                cx,
                &mut output,
                zoned
                    .time_zone()
                    .to_offset_info(time)
                    .abbreviation()
                    .as_bytes(),
            )?,
            Some(
                spec @ (b'd' | b'H' | b'I' | b'j' | b'm' | b'b' | b'B' | b'M' | b'S' | b'U' | b'V'
                | b'w' | b'a' | b'A' | b'y' | b'Y' | b'z'),
            ) => {
                let Ok(formatted) = strtime::format([b'%', spec], &zoned) else {
                    return set(cx, out, "");
                };
                append(cx, &mut output, formatted.as_bytes())?;
            }
            Some(spec) => append(cx, &mut output, &[b'%', spec])?,
        }
    }
    set(cx, out, output)
}

pub(super) fn uuid(cx: &mut Cx<'_>, args: &[&[u8]]) -> CmdResult {
    let [out, options @ ..] = args else {
        return Err(CmdError::status(
            "UUID sub-command requires an output variable.",
        ));
    };
    let mut namespace = b"".as_slice();
    let mut name = b"".as_slice();
    let mut algorithm = b"MD5".as_slice();
    let mut upper = false;
    let mut iter = options.iter().copied();
    while let Some(option) = iter.next() {
        let missing = || {
            CmdError::status(format!(
                "UUID sub-command, {} requires a value.",
                option.to_str_lossy()
            ))
        };
        match option {
            b"NAMESPACE" => namespace = iter.next().ok_or_else(missing)?,
            b"NAME" => name = iter.next().ok_or_else(missing)?,
            b"TYPE" => algorithm = iter.next().ok_or_else(missing)?,
            b"UPPER" => upper = true,
            _ => {
                return Err(CmdError::status(format!(
                    "UUID sub-command does not recognize option {}.",
                    option.to_str_lossy()
                )));
            }
        }
    }

    let (algo, version) = match algorithm {
        b"MD5" => (HashAlgo::Md5, 3),
        b"SHA1" => (HashAlgo::Sha1, 5),
        _ => {
            return Err(CmdError::status(format!(
                "UUID sub-command, unknown TYPE '{}'.",
                algorithm.to_str_lossy()
            )));
        }
    };
    let mut data = decode_uuid(namespace)
        .ok_or_else(|| CmdError::status("UUID sub-command, malformed NAMESPACE UUID."))?;
    data.extend_from_slice(name);
    let digest = algo.hex_digest(&data);
    let invalid_digest = || CmdError::status("UUID sub-command could not read the digest.");
    let mut uuid: Vec<u8> = digest
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .take(16)
        .map(|pair| decode_hex(pair))
        .collect::<Option<_>>()
        .ok_or_else(invalid_digest)?;
    let byte = uuid.get_mut(6).ok_or_else(invalid_digest)?;
    *byte = (*byte & 0x0f) | (version << 4);
    let byte = uuid.get_mut(8).ok_or_else(invalid_digest)?;
    *byte = (*byte & 0x3f) | 0x80;
    let mut result = String::with_capacity(36);
    for (i, byte) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            result.push('-');
        }
        let _ = write!(result, "{byte:02x}");
    }
    if upper {
        result.make_ascii_uppercase();
    }
    set(cx, out, result)
}

fn decode_uuid(input: &[u8]) -> Option<Vec<u8>> {
    let mut groups = input.split(|&byte| byte == b'-');
    let mut bytes = Vec::with_capacity(16);
    for length in [8, 4, 4, 4, 12] {
        let group = groups.next().filter(|group| group.len() == length)?;
        for pair in group.as_chunks::<2>().0 {
            bytes.push(decode_hex(pair)?);
        }
    }
    groups.next().is_none().then_some(bytes)
}

fn decode_hex(pair: &[u8]) -> Option<u8> {
    if !pair.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
}
