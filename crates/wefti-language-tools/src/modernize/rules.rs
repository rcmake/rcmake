use wefti_syntax::Argument;

use crate::fmt::TextEdit;
use crate::lint::edits::{CommandView, glob_configure_depends};

use super::view::{View, edit};

pub(super) fn exec_program(view: View<'_>) -> Option<Vec<TextEdit>> {
    let (exe, rest) = view.args().split_first()?;
    if !process_operand(exe) {
        return None;
    }

    let (directory, options) = match rest.split_first() {
        Some((directory, options)) if !legacy_process_keyword(&directory.text) => {
            if process_keyword(&directory.text) || directory.text.starts_with(b"-") {
                return None;
            }
            (Some(directory), options)
        }
        _ => (None, rest),
    };

    let mut edits = vec![edit(view.name()?, b"execute_process".as_slice())];
    edits.push(view.before(exe, b"COMMAND ")?);
    let mut options = options.iter().peekable();
    let mut saw_args = false;
    let mut saw_output = false;
    let mut saw_result = false;
    let mut last_command_arg = None;
    while let Some(keyword) = options.next() {
        match keyword.text.as_slice() {
            b"ARGS" if !saw_args && !saw_output && !saw_result => {
                saw_args = true;
                while let Some(arg) = options.next_if(|arg| !legacy_process_keyword(&arg.text)) {
                    if !process_operand(arg) {
                        return None;
                    }
                    last_command_arg = Some(arg);
                }
                last_command_arg?;
                edits.push(view.remove_arg(keyword));
            }
            b"OUTPUT_VARIABLE" | b"RETURN_VALUE" => {
                let output = keyword.text.as_slice() == b"OUTPUT_VARIABLE";
                let seen = if output {
                    &mut saw_output
                } else {
                    &mut saw_result
                };
                if *seen {
                    return None;
                }
                *seen = true;
                let variable = options.next()?;
                if variable.text.is_empty()
                    || legacy_process_keyword(&variable.text)
                    || process_keyword(&variable.text)
                {
                    return None;
                }
                if !output {
                    edits.push(edit(keyword.span.clone(), b"RESULT_VARIABLE".as_slice()));
                }
            }
            _ => return None,
        }
    }

    if let Some(directory) = directory {
        if let Some(last) = last_command_arg {
            edits.push(view.remove_arg(directory));
            let mut working_dir = b" WORKING_DIRECTORY ".to_vec();
            working_dir.extend_from_slice(view.raw(directory)?);
            // Keep a separator when the next token is adjacent to this argument.
            if view
                .source
                .get(last.span.end)
                .is_some_and(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b')' | b'#'))
            {
                working_dir.push(b' ');
            }
            edits.push(edit(last.span.end..last.span.end, working_dir));
        } else {
            edits.push(view.before(directory, b"WORKING_DIRECTORY ")?);
        }
    }
    Some(edits)
}

fn legacy_process_keyword(text: &[u8]) -> bool {
    matches!(text, b"ARGS" | b"OUTPUT_VARIABLE" | b"RETURN_VALUE")
}

fn process_keyword(text: &[u8]) -> bool {
    matches!(
        text,
        b"COMMAND"
            | b"WORKING_DIRECTORY"
            | b"TIMEOUT"
            | b"RESULT_VARIABLE"
            | b"RESULTS_VARIABLE"
            | b"OUTPUT_VARIABLE"
            | b"ERROR_VARIABLE"
            | b"INPUT_FILE"
            | b"OUTPUT_FILE"
            | b"ERROR_FILE"
            | b"OUTPUT_QUIET"
            | b"ERROR_QUIET"
            | b"COMMAND_ECHO"
            | b"OUTPUT_STRIP_TRAILING_WHITESPACE"
            | b"ERROR_STRIP_TRAILING_WHITESPACE"
            | b"ENCODING"
            | b"ECHO_OUTPUT_VARIABLE"
            | b"ECHO_ERROR_VARIABLE"
            | b"COMMAND_ERROR_IS_FATAL"
    )
}

fn process_operand(arg: &Argument) -> bool {
    // The legacy command passes text through a shell. Leave shell syntax and
    // command strings for manual review.
    let text = arg.text.as_slice();
    !text.is_empty()
        && !legacy_process_keyword(text)
        && !process_keyword(text)
        && !text.iter().any(|byte| {
            byte.is_ascii_whitespace()
                || matches!(
                    byte,
                    b'&' | b'|' | b'<' | b'>' | b';' | b'`' | b'\'' | b'"' | b'*' | b'?' | b'~'
                )
        })
        && !text.windows(2).any(|pair| pair == b"$(")
}

pub(super) fn add_definitions(view: View<'_>) -> Option<Vec<TextEdit>> {
    if view.args().is_empty() {
        return None;
    }
    let mut edits = vec![edit(view.name()?, b"add_compile_definitions".as_slice())];
    for arg in view.args() {
        let (start, raw) = view.content(arg)?;
        let definition = raw
            .strip_prefix(b"-D")
            .or_else(|| raw.strip_prefix(b"/D"))?;
        let first = *definition.first()?;
        if !(first.is_ascii_alphabetic() || first == b'_') || definition.contains(&b';') {
            return None;
        }
        edits.push(edit(start..start + 2, b"".as_slice()));
    }
    Some(edits)
}

pub(super) fn glob(view: View<'_>) -> Option<Vec<TextEdit>> {
    let [kind, variable, arguments @ ..] = view.args() else {
        return None;
    };
    if !matches!(kind.text.as_slice(), b"GLOB" | b"GLOB_RECURSE") {
        return None;
    }
    if variable.text.is_empty() {
        return None;
    }
    let mut has_expression = false;
    let mut arguments = arguments.iter();
    while let Some(arg) = arguments.next() {
        match arg.text.as_slice() {
            b"CONFIGURE_DEPENDS" => return None,
            b"LIST_DIRECTORIES" => {
                let value = &arguments.next()?.text;
                if !value.starts_with(b"$")
                    && !wefti_base::truth::is_on(value)
                    && !wefti_base::truth::is_off(value)
                {
                    return None;
                }
            }
            b"RELATIVE" => {
                arguments.next()?;
                arguments.as_slice().first()?;
            }
            b"FOLLOW_SYMLINKS" => {
                if kind.text.as_slice() == b"GLOB_RECURSE" {
                    arguments.as_slice().first()?;
                }
            }
            _ => has_expression = true,
        }
    }
    if !has_expression {
        return None;
    }
    glob_configure_depends(CommandView::new(view.file, view.concrete.command_index)?)
        .map(|fix| fix.edits)
}

pub(super) fn tll_keyword(view: View<'_>) -> Option<Vec<TextEdit>> {
    let (_, libraries) = view.args().split_first()?;
    if !link_items(libraries) {
        return None;
    }
    Some(vec![view.before(libraries.first()?, b"PRIVATE ")?])
}

pub(super) fn link_items(libraries: &[Argument]) -> bool {
    let mut expects_item = false;
    for arg in libraries {
        let text = arg.text.as_slice();
        let qualifier = matches!(text, b"debug" | b"optimized" | b"general");
        if link_keyword(text) || (expects_item && (qualifier || text.is_empty())) {
            return false;
        }
        expects_item = qualifier;
    }
    !expects_item
}

pub(super) fn link_keyword(text: &[u8]) -> bool {
    matches!(
        text,
        b"PRIVATE"
            | b"PUBLIC"
            | b"INTERFACE"
            | b"LINK_PRIVATE"
            | b"LINK_PUBLIC"
            | b"LINK_INTERFACE_LIBRARIES"
    )
}

pub(super) fn python(view: View<'_>) -> Option<Vec<TextEdit>> {
    let (package, options) = view.args().split_first()?;
    let component: &[u8] = match package.text.as_slice() {
        b"PythonInterp" => b" COMPONENTS Interpreter",
        b"PythonLibs" => b" COMPONENTS Development",
        _ => return None,
    };
    let (start, raw) = view.content(package)?;
    if raw != package.text.as_slice() {
        return None;
    }
    // The replacement uses the bundled module and its component names.
    if options.iter().enumerate().any(|(index, arg)| {
        let text = arg.text.as_slice();
        !matches!(
            text,
            b"REQUIRED" | b"QUIET" | b"EXACT" | b"MODULE" | b"GLOBAL"
        ) && (index != 0 || version_range(text, true).is_none())
    }) {
        return None;
    }
    let end = options.last().unwrap_or(package).span.end;
    Some(vec![
        edit(start..start + raw.len(), b"Python3".as_slice()),
        edit(end..end, component),
    ])
}

pub(super) fn minimum_version(view: View<'_>) -> Option<Vec<TextEdit>> {
    let (keyword, version) = match view.args() {
        [keyword, version] => (keyword, version),
        [keyword, version, fatal] if fatal.text.as_slice() == b"FATAL_ERROR" => (keyword, version),
        _ => return None,
    };
    if keyword.text.as_slice() != b"VERSION" {
        return None;
    }
    let (start, raw) = view.content(version)?;
    let (major, minor) = version_range(raw, false)?;
    if (major, minor) >= (3, 10) {
        return None;
    }
    Some(vec![edit(
        start..start + raw.len(),
        b"3.10...4.5".as_slice(),
    )])
}

fn version_range(text: &[u8], allow_exclusive: bool) -> Option<(u32, u32)> {
    if let Some(separator) = text.windows(3).position(|part| part == b"...") {
        let upper = text.get(separator + 3..)?;
        let upper = if allow_exclusive {
            upper.strip_prefix(b"<").unwrap_or(upper)
        } else {
            upper
        };
        version_number(upper)?;
        version_number(text.get(..separator)?)
    } else {
        version_number(text)
    }
}

fn version_number(text: &[u8]) -> Option<(u32, u32)> {
    let mut parts = core::str::from_utf8(text).ok()?.split('.');
    let major = number(parts.next()?)?;
    let minor = match parts.next() {
        Some(part) => number(part)?,
        None => 0,
    };
    for part in parts.by_ref().take(2) {
        number(part)?;
    }
    parts.next().is_none().then_some((major, minor))
}

fn number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}
