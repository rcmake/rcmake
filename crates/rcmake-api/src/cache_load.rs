//! Read the `CMakeCache.txt` file of a configured build directory.

#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::path::Path;

use rcmake_base::BString;
use rcmake_host::{FileKind, Follow, Host, HostError, HostResult, ReadRange};
use rcmake_model::{Cache, CacheEntry, CacheType, PropertyMap};

/// Largest `CMakeCache.txt` that [load_cache] reads.
pub const MAX_CACHE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Largest number of cache entries, or of entry properties, that [load_cache] accepts.
pub const MAX_CACHE_ENTRIES: usize = 250_000;

/// Load the cache entries from `<build_dir>/CMakeCache.txt` through the host.
///
/// A missing file gives an empty cache. The loader keeps the help text, the
/// type, and the `ADVANCED`, `MODIFIED`, and `STRINGS` properties of each
/// entry. It ignores comment lines and lines that are not cache entries. An
/// untyped entry gets the `UNINITIALIZED` type. An unknown type gets `STRING`.
///
/// # Errors
///
/// Return a host error if the path is not a regular file, if the host cannot
/// read it, if the file is larger than [MAX_CACHE_FILE_BYTES], or if the
/// file has more than [MAX_CACHE_ENTRIES] entries or entry properties.
pub fn load_cache(host: &dyn Host, build_dir: &Path) -> HostResult<Cache> {
    let path = build_dir.join("CMakeCache.txt");
    match host.metadata(&path, Follow::Yes) {
        Ok(meta) if meta.kind == FileKind::File => {}
        Ok(_) => {
            return Err(HostError::unsupported(
                "CMakeCache.txt is not a regular file",
            ));
        }
        Err(err) if err.kind == ErrorKind::NotFound => return Ok(Cache::default()),
        Err(err) => return Err(err),
    }
    let data = host.read(
        &path,
        ReadRange::All {
            limit: MAX_CACHE_FILE_BYTES.saturating_add(1),
        },
    )?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_CACHE_FILE_BYTES {
        return Err(HostError::unsupported("CMakeCache.txt is too large"));
    }
    parse_cache(&data)
}

/// Parse the text of a `CMakeCache.txt` file.
fn parse_cache(data: &[u8]) -> HostResult<Cache> {
    let too_many = || HostError::unsupported("CMakeCache.txt has too many entries");
    let mut entries = 0usize;
    let mut cache = Cache::default();
    let mut properties = Vec::new();
    let mut help = BString::default();
    for line in data.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(comment) = line.strip_prefix(b"//") {
            // A `\n` escape at the start of a help line starts a new line of help text.
            if let Some(rest) = comment.strip_prefix(b"\\n") {
                help.push(b'\n');
                help.extend_from_slice(rest);
            } else {
                help.extend_from_slice(comment);
            }
            continue;
        }
        let description = std::mem::take(&mut help);
        if line.starts_with(b"#") {
            continue;
        }
        let Some((name, ty, value)) = parse_entry(line) else {
            continue;
        };
        if ty == CacheType::Internal
            && let Some((owner, property)) = [b"ADVANCED".as_slice(), b"MODIFIED", b"STRINGS"]
                .into_iter()
                .find_map(|property| {
                    let owner = name.strip_suffix(property)?.strip_suffix(b"-")?;
                    Some((owner, property))
                })
        {
            if properties.len() >= MAX_CACHE_ENTRIES {
                return Err(too_many());
            }
            properties.push((BString::from(owner), property, BString::from(value)));
            continue;
        }
        if !cache.contains(name) {
            if entries >= MAX_CACHE_ENTRIES {
                return Err(too_many());
            }
            entries += 1;
        }
        cache.insert(
            BString::from(name),
            CacheEntry {
                value: BString::from(value),
                ty,
                help: description,
                advanced: false,
                props: PropertyMap::default(),
            },
        );
    }
    for (owner, property, value) in properties {
        if let Some(entry) = cache.get_mut(&owner) {
            if property == b"ADVANCED" {
                entry.advanced = rcmake_base::truth::is_on(&value);
            }
            entry.props.set(BString::from(property), value);
        }
    }
    Ok(cache)
}

/// Split `NAME:TYPE=VALUE`, `"NAME":TYPE=VALUE`, `NAME=VALUE`, or `"NAME"=VALUE`.
fn parse_entry(line: &[u8]) -> Option<(&[u8], CacheType, &[u8])> {
    let (name, rest) = match line.strip_prefix(b"\"") {
        Some(inner) => {
            let end = inner.iter().position(|byte| *byte == b'"')?;
            (inner.get(..end)?, inner.get(end + 1..)?)
        }
        None => {
            let end = line.iter().position(|byte| matches!(byte, b':' | b'='))?;
            (line.get(..end)?, line.get(end..)?)
        }
    };
    if name.is_empty() {
        return None;
    }
    let (ty, value) = if let Some(typed) = rest.strip_prefix(b":") {
        let eq = typed.iter().position(|byte| *byte == b'=')?;
        let text = typed.get(..eq)?;
        let ty = CacheType::parse(text).unwrap_or(CacheType::String);
        (ty, typed.get(eq + 1..)?)
    } else {
        (CacheType::Uninitialized, rest.strip_prefix(b"=")?)
    };
    Some((name, ty, clean_value(value)))
}

/// Remove trailing blanks and one pair of enclosing single quotes.
///
/// A value that has only blanks stays as it is.
fn clean_value(value: &[u8]) -> &[u8] {
    let trimmed = value
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r'))
        .and_then(|last| value.get(..=last))
        .unwrap_or(value);
    match trimmed {
        [b'\'', inner @ .., b'\''] => inner,
        _ => trimmed,
    }
}

#[cfg(test)]
mod tests {
    use rcmake_host::PureHost;

    use super::*;

    #[test]
    fn loads_typed_untyped_quoted_and_property_entries() -> HostResult<()> {
        let host = PureHost::default();
        let build = Path::new("/work/build");
        host.seed_file(
            &build.join("CMakeCache.txt"),
            b"# comment\n//Home of the project\n//\\nsecond line\nCMAKE_HOME_DIRECTORY:INTERNAL=/work\n\
CMAKE_EXPORT_COMPILE_COMMANDS:BOOL=ON  \nPLAIN=value\n\"A:B\":STRING='quoted'\n\
FLAG:BOOL=OFF\nFLAG-ADVANCED:INTERNAL=1\nBAD LINE\n",
        )?;
        let cache = load_cache(&host, build)?;
        let home = cache
            .get(b"CMAKE_HOME_DIRECTORY")
            .ok_or_else(|| HostError::unsupported("missing home"))?;
        assert_eq!(home.value.as_slice(), b"/work");
        assert_eq!(home.ty, CacheType::Internal);
        assert_eq!(home.help.as_slice(), b"Home of the project\nsecond line");
        assert_eq!(
            cache
                .get(b"CMAKE_EXPORT_COMPILE_COMMANDS")
                .map(|entry| entry.value.as_slice()),
            Some(b"ON".as_slice())
        );
        assert_eq!(
            cache.get(b"PLAIN").map(|entry| entry.ty),
            Some(CacheType::Uninitialized)
        );
        assert_eq!(
            cache.get(b"A:B").map(|entry| entry.value.as_slice()),
            Some(b"quoted".as_slice())
        );
        assert!(cache.get(b"FLAG").is_some_and(|entry| entry.advanced));
        assert!(cache.get(b"FLAG-ADVANCED").is_none());
        Ok(())
    }

    #[test]
    fn keeps_values_that_have_only_blanks() -> HostResult<()> {
        let cache = parse_cache(b"SPACE:STRING=   \nTRAIL:STRING=a  \n")?;
        assert_eq!(
            cache.get(b"SPACE").map(|entry| entry.value.as_slice()),
            Some(b"   ".as_slice())
        );
        assert_eq!(
            cache.get(b"TRAIL").map(|entry| entry.value.as_slice()),
            Some(b"a".as_slice())
        );
        Ok(())
    }

    #[test]
    fn rejects_too_many_entries() {
        let mut text = Vec::new();
        for index in 0..=MAX_CACHE_ENTRIES {
            text.extend_from_slice(format!("V{index}:STRING=x\n").as_bytes());
        }
        assert!(parse_cache(&text).is_err());
        let mut text = b"V:STRING=x\n".to_vec();
        for _ in 0..=MAX_CACHE_ENTRIES {
            text.extend_from_slice(b"V-ADVANCED:INTERNAL=1\n");
        }
        assert!(parse_cache(&text).is_err());
        let mut text = Vec::new();
        for _ in 0..=MAX_CACHE_ENTRIES {
            text.extend_from_slice(b"SAME:STRING=x\n");
        }
        assert!(parse_cache(&text).is_ok());
    }

    #[test]
    fn a_missing_file_gives_an_empty_cache() -> HostResult<()> {
        let host = PureHost::default();
        let cache = load_cache(&host, Path::new("/nowhere"))?;
        assert!(cache.get(b"CMAKE_HOME_DIRECTORY").is_none());
        Ok(())
    }
}
