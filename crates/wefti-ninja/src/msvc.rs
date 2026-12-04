// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeSet;

use crate::graph::normalize;
use crate::{NinjaError, invalid};

pub(crate) fn filter(
    output: &mut Vec<u8>,
    prefix: &str,
    windows: bool,
    dependencies: &mut BTreeSet<String>,
) -> Result<(), NinjaError> {
    let prefix = if prefix.is_empty() {
        "Note: including file:"
    } else {
        prefix
    };
    let mut filtered = Vec::new();
    for line in output.split_inclusive(|&byte| byte == b'\n') {
        if let Some(path) = line.strip_prefix(prefix.as_bytes()) {
            let path = std::str::from_utf8(path)
                .map_err(|_| invalid("MSVC dependency path is not UTF-8"))?
                .trim();
            if !path.is_empty() {
                dependencies.insert(normalize(path, windows));
            }
        } else {
            filtered.extend_from_slice(line);
        }
    }
    *output = filtered;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_diagnostics_and_filters_localized_include_lines() -> Result<(), NinjaError> {
        let mut output = b"warning: 1\r\nHeader:    C:\\a\\b.h\r\nlast".to_vec();
        let mut deps = BTreeSet::new();
        filter(&mut output, "Header:", true, &mut deps)?;
        assert_eq!(output, b"warning: 1\r\nlast");
        assert_eq!(deps.into_iter().collect::<Vec<_>>(), ["C:/a/b.h"]);
        let mut output = b"Note: including file: one.h\n".to_vec();
        let mut deps = BTreeSet::new();
        filter(&mut output, "", false, &mut deps)?;
        assert!(output.is_empty());
        assert!(deps.contains("one.h"));
        Ok(())
    }
}
