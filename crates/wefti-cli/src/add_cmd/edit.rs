// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{collections::BTreeSet, ops::Range};

use wefti_base::Limits;
use wefti_diag::{SourceMap, source::SourceKind};
use wefti_fetch::DeclaredEntry;
use wefti_language_tools::fmt::{FormatLimits, FormatStyle, TextEdit, format_bytes};
use wefti_syntax::{
    Argument, CommandInvocation,
    concrete::{ConcreteListFile, TokenKind, parse_concrete},
};

use super::{
    registry,
    resolve::{Dependency, Source},
    spec::validate_identifier,
};

pub(super) struct Project<'a> {
    text: &'a [u8],
    parsed: ConcreteListFile,
    scopes: Vec<Option<usize>>,
}

impl<'a> Project<'a> {
    pub(super) fn parse(text: &'a [u8]) -> Result<Self, String> {
        let mut sources = SourceMap::default();
        let source = sources
            .add("CMakeLists.txt".into(), SourceKind::File, text.into())
            .ok_or("Cannot register CMakeLists.txt.")?;
        let parsed = parse_concrete(text, source, SourceKind::File, &Limits::default())
            .map_err(|(error, _)| format!("Cannot parse CMakeLists.txt. {error}"))?;
        let mut flow = Vec::new();
        let mut definition_depth = 0usize;
        let mut scopes = Vec::with_capacity(parsed.commands.len());
        for (index, command) in parsed.list_file.commands.iter().enumerate() {
            match command.lower.as_slice() {
                b"endfunction" | b"endmacro" => {
                    definition_depth = definition_depth.saturating_sub(1);
                    flow.pop();
                }
                b"endif" | b"endblock" | b"endforeach" | b"endwhile" | b"else" | b"elseif" => {
                    flow.pop();
                }
                _ => {}
            }
            scopes.push((definition_depth == 0).then(|| flow.last().copied().unwrap_or(0)));
            match command.lower.as_slice() {
                b"function" | b"macro" => {
                    definition_depth += 1;
                    flow.push(index + 1);
                }
                b"if" | b"else" | b"elseif" | b"foreach" | b"while" | b"block" => {
                    flow.push(index + 1);
                }
                _ => {}
            }
        }
        Ok(Self {
            text,
            parsed,
            scopes,
        })
    }

    fn commands(&self) -> impl DoubleEndedIterator<Item = (usize, &CommandInvocation)> + '_ {
        self.parsed.list_file.commands.iter().enumerate()
    }

    fn root_commands(&self) -> impl DoubleEndedIterator<Item = (usize, &CommandInvocation)> + '_ {
        self.commands()
            .filter(|(index, _)| self.scopes.get(*index) == Some(&Some(0)))
    }

    pub(super) fn target(&self, requested: Option<&str>) -> Result<(usize, &str), String> {
        let targets: Vec<_> = self
            .commands()
            .filter(|(index, _)| self.scopes.get(*index).is_some_and(Option::is_some))
            .filter_map(|(index, cmd)| {
                if !matches!(cmd.lower.as_slice(), b"add_executable" | b"add_library")
                    || cmd
                        .args
                        .iter()
                        .skip(1)
                        .any(|arg| matches!(arg.text.as_slice(), b"IMPORTED" | b"ALIAS"))
                {
                    return None;
                }
                let name = std::str::from_utf8(first_arg(cmd)?).ok()?;
                validate_identifier(name, "project target", false).ok()?;
                Some((index, name))
            })
            .collect();
        let listed = if targets.is_empty() {
            "(none)".into()
        } else {
            targets
                .iter()
                .map(|(_, name)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        match (requested, targets.as_slice()) {
            (None, [target]) => Ok(*target),
            (None, _) => Err(format!(
                "Targets in CMakeLists.txt: {listed}. Select one with --target <name>."
            )),
            (Some(name), _) => {
                let mut matching = targets.into_iter().filter(|(_, target)| *target == name);
                let found = matching.next().ok_or_else(|| {
                    format!("Target {name:?} was not found in CMakeLists.txt. Available targets: {listed}.")
                })?;
                if matching.next().is_some() {
                    return Err(format!(
                        "Target {name:?} has multiple definitions in CMakeLists.txt."
                    ));
                }
                Ok(found)
            }
        }
    }

    pub(super) fn link_visibility(
        &self,
        target_index: usize,
        target: &str,
        requested: Option<&'static str>,
    ) -> Result<&'static str, String> {
        let definition = self
            .parsed
            .list_file
            .commands
            .get(target_index)
            .ok_or("Cannot locate the project target.")?;
        let interface = definition.lower == "add_library"
            && definition
                .args
                .get(1)
                .is_some_and(|arg| arg.text == "INTERFACE");
        if interface && requested.is_some_and(|visibility| visibility != "INTERFACE") {
            return Err(format!(
                "Target {target:?} is an interface library. Use --interface."
            ));
        }
        if self.commands().any(|(_, cmd)| {
            cmd.lower == "target_link_libraries"
                && first_arg(cmd) == Some(target.as_bytes())
                && cmd.args.get(1).is_some_and(|arg| !is_visibility(arg))
        }) {
            return Err(format!(
                "Target {target:?} uses the plain target_link_libraries signature. Change its existing calls to use link visibility keywords before adding a dependency."
            ));
        }
        Ok(requested.unwrap_or(if interface { "INTERFACE" } else { "PRIVATE" }))
    }

    pub(super) fn declares(&self, name: &str) -> bool {
        self.commands().any(|(_, cmd)| {
            matches!(
                cmd.lower.as_slice(),
                b"fetchcontent_declare" | b"find_package"
            ) && has_first_arg(cmd, name)
        })
    }

    fn fetch_include(&self) -> Option<usize> {
        self.root_commands().find_map(|(index, cmd)| {
            (cmd.lower == "include" && has_first_arg(cmd, "FetchContent")).then_some(index)
        })
    }

    // A multiline name in an unlocked declaration records ownership of the shared include.
    // This uses the declaration's layout so an unlocked edit needs no extra CMake command.
    fn carries_include(&self, cmd: &CommandInvocation) -> bool {
        cmd.lower == "fetchcontent_declare"
            && cmd.args.first().is_some_and(|name| name.line > cmd.line)
    }

    fn unlocked_include(&self) -> bool {
        if self.commands().any(|(_, cmd)| {
            cmd.lower == "add_subdirectory"
                || (cmd.lower == "include" && !has_first_arg(cmd, "FetchContent"))
        }) {
            return false;
        }
        self.fetch_include().is_some_and(|index| {
            let include = self.parsed.list_file.commands.get(index);
            include.is_some_and(|cmd| {
                self.text.get(cmd.span.clone()) == Some(b"include(\"FetchContent\")")
            }) && self
                .root_commands()
                .any(|(_, cmd)| self.carries_include(cmd))
        })
    }

    pub(super) fn add(
        &self,
        dep: &Dependency,
        target_index: usize,
        no_lock: bool,
    ) -> Result<(Vec<u8>, bool), String> {
        let entry = &dep.entry;
        let base = self
            .root_commands()
            .find(|(_, cmd)| cmd.lower == "project")
            .or_else(|| {
                self.root_commands()
                    .find(|(_, cmd)| cmd.lower == "cmake_minimum_required")
            })
            .or_else(|| self.root_commands().next())
            .map_or(target_index, |(index, _)| index);
        let mut edits = Vec::new();
        let mut inserted_include = false;
        let newline = if self.text.windows(2).any(|pair| pair == b"\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        match &dep.source {
            Source::Find => {
                let mut find = format!("find_package({} REQUIRED", entry.name);
                if !entry.components.is_empty() {
                    find.push_str(" COMPONENTS ");
                    find.push_str(&entry.components.join(" "));
                }
                find.push(')');
                if let Some(anchor) = target_index.checked_sub(1) {
                    self.insert_after_with_indent(
                        &mut edits,
                        anchor,
                        target_index,
                        &find,
                        newline,
                    )?;
                } else {
                    let start = self.bom_len();
                    edits.push(TextEdit {
                        range: start..start,
                        replacement: format!("{find}{newline}").into(),
                    });
                }
            }
            source => {
                let include = self.fetch_include();
                inserted_include = include.is_none();
                if inserted_include {
                    let command = if no_lock {
                        "include(\"FetchContent\")"
                    } else {
                        "include(FetchContent)"
                    };
                    self.insert_after(&mut edits, base, command, newline)?;
                }
                let anchor = self
                    .root_commands()
                    .rfind(|(_, cmd)| cmd.lower == "fetchcontent_declare")
                    .map_or(include.unwrap_or(base), |(index, _)| {
                        index.max(include.unwrap_or(base))
                    });
                let name = &entry.name;
                let name_prefix = if no_lock && (inserted_include || self.unlocked_include()) {
                    format!("{newline}  ")
                } else {
                    String::new()
                };
                let mut block = format!("FetchContent_Declare({name_prefix}{name}{newline}");
                match source {
                    Source::Git { repository } => {
                        let commit = entry
                            .pinned_commit
                            .as_deref()
                            .ok_or("Missing Git commit pin.")?;
                        block.push_str(&format!(
                            "  GIT_REPOSITORY {repository}{newline}  GIT_TAG {commit}"
                        ));
                        if let Some(tag) = &entry.tag {
                            block.push_str(&format!(" # {tag}"));
                        }
                    }
                    Source::Archive => {
                        let hash = entry
                            .sha256
                            .as_deref()
                            .ok_or("Missing archive SHA-256 pin.")?;
                        block.push_str(&format!(
                            "  URL \"{}\"{newline}  URL_HASH SHA256={hash}",
                            entry.spec
                        ));
                    }
                    Source::Find => return Err("Expected a FetchContent source.".into()),
                }
                block.push_str(&format!(
                    "{newline}){newline}FetchContent_MakeAvailable({name})"
                ));
                self.insert_after(&mut edits, anchor, &block, newline)?;
            }
        }
        let target = entry
            .cmake_target
            .as_deref()
            .ok_or("Missing project target.")?;
        let link = entry
            .link_target
            .as_deref()
            .ok_or("Missing link library.")?;
        let anchor = self
            .commands()
            .rfind(|(index, cmd)| {
                self.scopes.get(*index) == self.scopes.get(target_index)
                    && *index > target_index
                    && cmd.lower == "target_link_libraries"
                    && first_arg(cmd) == Some(target.as_bytes())
            })
            .map_or(target_index, |(index, _)| index);
        self.insert_after(
            &mut edits,
            anchor,
            &format!(
                "target_link_libraries({target} {} {link})",
                entry.visibility
            ),
            newline,
        )?;
        Ok((self.apply(edits)?, inserted_include))
    }

    fn insert_after(
        &self,
        edits: &mut Vec<TextEdit>,
        index: usize,
        block: &str,
        newline: &str,
    ) -> Result<(), String> {
        self.insert_after_with_indent(edits, index, index, block, newline)
    }

    fn insert_after_with_indent(
        &self,
        edits: &mut Vec<TextEdit>,
        index: usize,
        indent_index: usize,
        block: &str,
        newline: &str,
    ) -> Result<(), String> {
        let cmd = self
            .parsed
            .commands
            .get(index)
            .ok_or("Cannot locate the insertion command.")?;
        let mut tokens = self.parsed.tokens.iter().skip(cmd.close_paren_token);
        let end = tokens
            .next()
            .ok_or("Cannot locate the closing parenthesis.")?
            .span
            .end;
        let offset = tokens
            .take_while(|token| token.kind.is_comment() || token.kind == TokenKind::Space)
            .last()
            .map_or(end, |token| token.span.end);
        let name_start = self
            .parsed
            .commands
            .get(indent_index)
            .and_then(|command| self.parsed.tokens.get(command.name_token))
            .map_or(end, |token| token.span.start);
        let indent = self
            .text
            .get(..name_start)
            .and_then(|prefix| prefix.rsplit(|byte| *byte == b'\n').next())
            .filter(|prefix| prefix.iter().all(|byte| is_horizontal(*byte)))
            .unwrap_or_default();
        let formatted = format_bytes(
            block.as_bytes(),
            &FormatStyle::default(),
            &FormatLimits::default(),
        )
        .map_err(|error| format!("Cannot format the new CMake command. {error}"))?;
        let mut replacement = Vec::new();
        let formatted = formatted.output.trim_ascii_end();
        for line in formatted.split(|byte| *byte == b'\n') {
            replacement.extend_from_slice(newline.as_bytes());
            replacement.extend_from_slice(indent);
            replacement.extend_from_slice(line.strip_suffix(b"\r").unwrap_or(line));
        }
        edits.push(TextEdit {
            range: offset..offset,
            replacement: replacement.into(),
        });
        Ok(())
    }

    fn bom_len(&self) -> usize {
        if self.text.starts_with(b"\xef\xbb\xbf") {
            3
        } else {
            0
        }
    }

    pub(super) fn remove(
        &self,
        name: &str,
        target: &str,
        entry: Option<&DeclaredEntry>,
        added_include: bool,
        has_lock: bool,
    ) -> Result<(Vec<u8>, bool), String> {
        let mut edits = Vec::new();
        let mut removed_commands = BTreeSet::new();
        let mut fetch = false;
        let mut declared_name = None;
        for (index, cmd) in self.commands() {
            if !has_first_arg(cmd, name) {
                continue;
            }
            let matches = match cmd.lower.as_slice() {
                b"fetchcontent_declare" if self.scopes.get(index) == Some(&Some(0)) => {
                    fetch = true;
                    true
                }
                b"find_package" => self.scopes.get(index).is_some_and(Option::is_some),
                _ => false,
            };
            if matches {
                declared_name = first_arg(cmd).and_then(|name| std::str::from_utf8(name).ok());
                removed_commands.insert(index);
                let owned_tag = if cmd.lower == "fetchcontent_declare" {
                    entry
                        .and_then(|entry| entry.tag.as_deref())
                        .or_else(|| self.generated_tag(cmd))
                } else {
                    None
                };
                edits.push(self.delete_command(index, cmd, owned_tag)?);
            }
        }
        let declared_name = declared_name
            .ok_or_else(|| format!("Dependency {name:?} is not declared in CMakeLists.txt."))?;
        if fetch {
            for (index, cmd) in self
                .root_commands()
                .filter(|(_, cmd)| cmd.lower == "fetchcontent_makeavailable")
            {
                let matches: Vec<_> = cmd
                    .args
                    .iter()
                    .filter(|arg| arg.text.eq_ignore_ascii_case(name.as_bytes()))
                    .collect();
                if matches.is_empty() {
                    continue;
                }
                if matches.len() == cmd.args.len() {
                    removed_commands.insert(index);
                    edits.push(self.delete_command(index, cmd, None)?);
                } else {
                    let first_kept = cmd
                        .args
                        .iter()
                        .position(|arg| !arg.text.eq_ignore_ascii_case(name.as_bytes()));
                    if let Some(first_kept) = first_kept
                        && let Some(previous) = first_kept
                            .checked_sub(1)
                            .and_then(|index| cmd.args.get(index))
                        && let Some(next) = cmd.args.get(first_kept)
                    {
                        let gap = previous.span.end..next.span.start;
                        if self
                            .text
                            .get(gap.clone())
                            .is_some_and(|bytes| bytes.iter().all(|byte| is_horizontal(*byte)))
                        {
                            edits.push(TextEdit {
                                range: gap,
                                replacement: Default::default(),
                            });
                        }
                    }
                    edits.extend(matches.into_iter().map(|arg| self.delete_arg(arg)));
                }
            }
        }

        let visibility = entry.map(|entry| entry.visibility.as_str());
        let conventional = format!("{declared_name}::{declared_name}");
        let library = entry.and_then(|entry| entry.link_target.as_deref());
        let registry_link = if fetch && library.is_none() {
            registry::lookup(declared_name)?.map(|package| package.link_target.as_str())
        } else {
            None
        };
        let libraries = [
            library.unwrap_or(&conventional),
            registry_link.unwrap_or(&conventional),
        ];
        if let Some(edit) = self.unlink(target, &libraries, visibility)? {
            edits.extend(edit);
        }
        let still_uses_fetch = self.commands().any(|(index, cmd)| {
            cmd.lower.starts_with(b"fetchcontent_") && !removed_commands.contains(&index)
        });
        let mut keep_include_flag = added_include;
        if fetch && !still_uses_fetch && (added_include || (!has_lock && self.unlocked_include())) {
            if let Some(index) = self.fetch_include()
                && let Some(cmd) = self.parsed.list_file.commands.get(index)
                && cmd.args.len() == 1
                && matches!(
                    self.text.get(cmd.span.clone()),
                    Some(b"include(FetchContent)" | b"include(\"FetchContent\")")
                )
            {
                edits.push(self.delete_command(index, cmd, None)?);
            }
            keep_include_flag = false;
        }
        Ok((self.apply(edits)?, keep_include_flag))
    }

    fn unlink(
        &self,
        target: &str,
        libraries: &[&str],
        visibility: Option<&str>,
    ) -> Result<Option<Vec<TextEdit>>, String> {
        for (index, cmd) in self.commands().rev() {
            if self.scopes.get(index).is_none_or(Option::is_none)
                || cmd.lower != "target_link_libraries"
                || first_arg(cmd) != Some(target.as_bytes())
            {
                continue;
            }
            let args = cmd.args.get(1..).unwrap_or_default();
            let sections: Vec<_> = args
                .iter()
                .enumerate()
                .filter_map(|(index, arg)| is_visibility(arg).then_some(index))
                .collect();
            for (position, arg) in args.iter().enumerate().rev() {
                if !libraries.iter().any(|library| arg.text == *library) {
                    continue;
                }
                let start = sections
                    .iter()
                    .rfind(|&&section| section < position)
                    .copied();
                let end = sections
                    .iter()
                    .find(|&&section| section > position)
                    .copied()
                    .unwrap_or(args.len());
                let keyword = start.and_then(|start| args.get(start));
                if visibility.is_some_and(|value| keyword.is_none_or(|arg| arg.text != value)) {
                    continue;
                }
                let first_item = start.map_or(0, |start| start + 1);
                let qualifier = position
                    .checked_sub(1)
                    .and_then(|previous| args.get(previous))
                    .filter(|arg| {
                        matches!(arg.text.as_slice(), b"debug" | b"optimized" | b"general")
                    });
                let item_count = 1 + usize::from(qualifier.is_some());
                if end - first_item == item_count && first_item <= 1 && end == args.len() {
                    return Ok(Some(vec![self.delete_command(index, cmd, None)?]));
                }
                let mut edits = vec![self.delete_arg(arg)];
                if let Some(qualifier) = qualifier {
                    edits.push(self.delete_arg(qualifier));
                }
                if end - first_item == item_count
                    && let Some(keyword) = keyword
                {
                    edits.push(self.delete_arg(keyword));
                }
                return Ok(Some(edits));
            }
        }
        Ok(None)
    }

    fn generated_tag(&self, cmd: &CommandInvocation) -> Option<&str> {
        let [_, repo, _, tag_key, pin] = cmd.args.as_slice() else {
            return None;
        };
        if repo.text != "GIT_REPOSITORY"
            || tag_key.text != "GIT_TAG"
            || pin.text.len() != 40
            || !pin.text.iter().all(u8::is_ascii_hexdigit)
        {
            return None;
        }
        let tail = self.text.get(pin.span.end..cmd.span.end)?;
        let comment = tail.strip_prefix(b" # ")?;
        let end = comment
            .iter()
            .position(|byte| *byte == b'\r' || *byte == b'\n')?;
        std::str::from_utf8(comment.get(..end)?).ok()
    }

    fn delete_command(
        &self,
        index: usize,
        cmd: &CommandInvocation,
        tag: Option<&str>,
    ) -> Result<TextEdit, String> {
        let concrete = self
            .parsed
            .commands
            .get(index)
            .ok_or("Cannot locate a dependency command.")?;
        let mut comments = Vec::new();
        for token in self
            .parsed
            .tokens
            .get(concrete.token_range.clone())
            .unwrap_or_default()
        {
            if token.kind.is_comment() {
                let comment = token.slice(self.text);
                if token.kind == TokenKind::LineComment
                    && tag.is_some_and(|tag| comment.strip_prefix(b"# ") == Some(tag.as_bytes()))
                {
                    continue;
                }
                comments.push(comment);
            }
        }
        let end = cmd.span.end;
        let tail = self.text.get(end..).unwrap_or_default();
        let trailing_comment = tail.iter().find(|byte| !is_horizontal(**byte)) == Some(&b'#');
        let leading = self.text.get(..cmd.span.start).unwrap_or_default();
        let horizontal_start = leading
            .iter()
            .rposition(|byte| !is_horizontal(*byte))
            .map_or(0, |index| index + 1);
        let indent = leading.get(horizontal_start..).unwrap_or_default();
        let preceding = leading.get(..horizontal_start).unwrap_or_default();
        let separator = if preceding.ends_with(b"\r\n") {
            2
        } else {
            usize::from(preceding.ends_with(b"\n"))
        };

        if comments.is_empty() && !trailing_comment {
            let start = horizontal_start - separator;
            let end = if start == self.bom_len() && cmd.lower == "find_package" {
                end + if tail.starts_with(b"\r\n") {
                    2
                } else {
                    usize::from(tail.starts_with(b"\n"))
                }
            } else {
                end
            };
            return Ok(TextEdit {
                range: start..end,
                replacement: Default::default(),
            });
        }

        let mut replacement = Vec::new();
        let newline: &[u8] = if separator == 2 { b"\r\n" } else { b"\n" };
        for comment in comments {
            if !replacement.is_empty() {
                replacement.extend_from_slice(newline);
                replacement.extend_from_slice(indent);
            }
            replacement.extend_from_slice(comment);
        }
        if trailing_comment && !replacement.is_empty() {
            replacement.extend_from_slice(newline);
        }
        Ok(TextEdit {
            range: cmd.span.clone(),
            replacement: replacement.into(),
        })
    }

    fn delete_arg(&self, arg: &Argument) -> TextEdit {
        let start = self
            .text
            .get(..arg.span.start)
            .unwrap_or_default()
            .iter()
            .rposition(|byte| !is_horizontal(*byte))
            .map_or(0, |index| index + 1);
        TextEdit {
            range: start..arg.span.end,
            replacement: Default::default(),
        }
    }

    fn apply(&self, mut edits: Vec<TextEdit>) -> Result<Vec<u8>, String> {
        edits.sort_by_key(|edit| edit.range.start);
        let mut text = Vec::with_capacity(self.text.len());
        let mut offset = 0;
        for edit in edits {
            text.extend_from_slice(
                self.text
                    .get(Range {
                        start: offset,
                        end: edit.range.start,
                    })
                    .ok_or("Overlapping or invalid dependency edits.")?,
            );
            text.extend_from_slice(edit.replacement.as_slice());
            offset = edit.range.end;
        }
        text.extend_from_slice(
            self.text
                .get(offset..)
                .ok_or("Invalid end of dependency edit.")?,
        );
        let reparsed = Project::parse(&text)?;
        if reparsed.parsed.list_file.warnings.len() > self.parsed.list_file.warnings.len() {
            return Err("The dependency edit introduces a CMake syntax warning.".into());
        }
        Ok(text)
    }
}

fn first_arg(cmd: &CommandInvocation) -> Option<&[u8]> {
    cmd.args.first().map(|arg| arg.text.as_slice())
}

fn has_first_arg(cmd: &CommandInvocation, name: &str) -> bool {
    first_arg(cmd).is_some_and(|arg| arg.eq_ignore_ascii_case(name.as_bytes()))
}

fn is_visibility(arg: &Argument) -> bool {
    matches!(
        arg.text.as_slice(),
        b"PRIVATE"
            | b"PUBLIC"
            | b"INTERFACE"
            | b"LINK_PRIVATE"
            | b"LINK_PUBLIC"
            | b"LINK_INTERFACE_LIBRARIES"
    )
}

fn is_horizontal(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}
