// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeSet;
use std::path::Path;

use crate::graph::normalize;
use crate::{NinjaError, invalid};

pub(crate) struct Parser<'a> {
    prefix: &'a str,
    dir: String,
    windows: bool,
    sources: &'a [&'a str],
}

impl<'a> Parser<'a> {
    pub(crate) fn new(prefix: &'a str, dir: &Path, windows: bool, sources: &'a [&'a str]) -> Self {
        Self {
            prefix: if prefix.is_empty() {
                "Note: including file:"
            } else {
                prefix
            },
            dir: normalize(
                &wefti_host::path::from_native_cmake(dir).to_string(),
                windows,
            ),
            windows,
            sources,
        }
    }

    pub(crate) fn filter(
        &self,
        output: &mut Vec<u8>,
        dependencies: &mut BTreeSet<String>,
    ) -> Result<(), NinjaError> {
        let mut filtered = Vec::new();
        let mut seen_include = false;
        for line in output.split_inclusive(|&byte| byte == b'\n') {
            if self.record_line(line, &mut seen_include, dependencies)? {
                filtered.extend_from_slice(line);
            }
        }
        *output = filtered;
        Ok(())
    }
    pub(crate) fn record_line(
        &self,
        line: &[u8],
        seen_include: &mut bool,
        dependencies: &mut BTreeSet<String>,
    ) -> Result<bool, NinjaError> {
        if let Some(path) = line.strip_prefix(self.prefix.as_bytes()) {
            let path = std::str::from_utf8(path)
                .map_err(|_| invalid("MSVC dependency path is not UTF-8"))?
                .trim();
            if !path.is_empty() {
                *seen_include = true;
                let normalized = normalize(path, self.windows);
                let path = if self.windows {
                    relative_path(&self.dir, &normalized)
                } else {
                    normalized
                };
                let lower = path.to_ascii_lowercase();
                if !lower.contains("program files") && !lower.contains("microsoft visual studio") {
                    dependencies.insert(path);
                }
                return Ok(false);
            }
        }
        let is_source = !*seen_include
            && self.sources.iter().any(|source| {
                let name = source.rsplit(['/', '\\']).next().unwrap_or(source);
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                line.eq_ignore_ascii_case(name.as_bytes())
            });
        Ok(!is_source)
    }
}

fn relative_path(dir: &str, path: &str) -> String {
    let root_len = |value: &str| {
        if let Some(unc) = value.strip_prefix("//") {
            unc.match_indices('/')
                .nth(1)
                .map_or(value.len(), |(index, _)| index + 2)
        } else if value.as_bytes().get(1..3) == Some(b":/") {
            2
        } else if value.starts_with('/') {
            1
        } else {
            0
        }
    };
    let dir_root = root_len(dir);
    let path_root = root_len(path);
    let (dir_root, dir_tail) = dir.split_at(dir_root);
    let (path_root, path_tail) = path.split_at(path_root);
    if path_root.is_empty() || !dir_root.eq_ignore_ascii_case(path_root) {
        return path.to_owned();
    }
    fn parts(value: &str) -> impl Iterator<Item = &str> {
        value.split('/').filter(|part| !part.is_empty())
    }
    let dir_parts = parts(dir_tail).collect::<Vec<_>>();
    let path_parts = parts(path_tail).collect::<Vec<_>>();
    let common = dir_parts
        .iter()
        .zip(&path_parts)
        .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
        .count();
    std::iter::repeat_n("..", dir_parts.len() - common)
        .chain(path_parts.iter().skip(common).copied())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_echo_and_system_headers_and_relativizes_generated_headers() -> Result<(), NinjaError>
    {
        let mut output = b"main.CPP\r\nwarning: 1\r\nHeader: C:\\Build\\gen\\b.h\r\nHeader: C:\\project\\src.h\r\nHeader: D:\\a.h\r\nHeader: C:\\PROGRAM FILES (x86)\\Windows Kits\\sdk.h\r\nHeader: C:\\SDK\\Microsoft Visual Studio\\vc.h\r\nHeader: C:\\Windows Kits\\custom.h\r\nlast".to_vec();
        let mut deps = BTreeSet::new();
        Parser::new("Header:", Path::new("c:/build"), true, &["../main.cpp"])
            .filter(&mut output, &mut deps)?;
        assert_eq!(output, b"warning: 1\r\nlast");
        assert_eq!(
            deps.into_iter().collect::<Vec<_>>(),
            [
                "../Windows Kits/custom.h",
                "../project/src.h",
                "D:/a.h",
                "gen/b.h"
            ]
        );
        let mut output = b"Note: including file: one.h\n".to_vec();
        let mut deps = BTreeSet::new();
        Parser::new("", Path::new("/b"), false, &[]).filter(&mut output, &mut deps)?;
        assert!(output.is_empty());
        assert!(deps.contains("one.h"));
        Ok(())
    }
}
