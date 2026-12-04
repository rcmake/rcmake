use wefti_syntax::ArgKind;

use crate::fmt::TextEdit;

use super::view::{View, edit};

pub(super) fn cxx_standard(view: View<'_>) -> Option<Vec<TextEdit>> {
    let set = view.command.lower.as_slice() == b"set";
    let values = match view.args() {
        [var, flags] if set && var.text.as_slice() == b"CMAKE_CXX_FLAGS" => {
            core::slice::from_ref(flags)
        }
        [append, var, flags @ ..]
            if !set
                && append.text.as_slice() == b"APPEND"
                && var.text.as_slice() == b"CMAKE_CXX_FLAGS" =>
        {
            flags
        }
        _ => return None,
    };

    let mut edits = Vec::new();
    let mut standard = None;
    let mut previous = None;
    let mut keeps_flags = false;
    for (index, arg) in values.iter().enumerate() {
        let (offset, raw) = view.content(arg)?;
        // Shell quoting or escapes can make a flag-looking word part of another argument.
        if raw
            .iter()
            .any(|byte| matches!(byte, b'\'' | b'"' | b'\\' | b'`' | b';'))
        {
            return None;
        }
        let mut replacement = Vec::new();
        let mut kept_from = None;
        let mut start = 0;
        for word in raw.split(u8::is_ascii_whitespace) {
            let end = start + word.len();
            if let Some(value) = word.strip_prefix(b"-std=") {
                let value = value.strip_prefix(b"c++")?;
                if !matches!(value, b"11" | b"14" | b"17" | b"20" | b"23") {
                    return None;
                }
                // string(APPEND) joins its arguments with no intervening space.
                if !set
                    && ((start == 0
                        && previous.is_some_and(|byte: u8| !byte.is_ascii_whitespace()))
                        || (end == raw.len()
                            && values
                                .get(index + 1..)?
                                .iter()
                                .find_map(|next| view.content(next)?.1.first().copied())
                                .is_some_and(|byte| !byte.is_ascii_whitespace())))
                {
                    return None;
                }
                let removal_start = if start > 0 && end == raw.len() {
                    start - 1
                } else {
                    start
                };
                replacement.extend_from_slice(raw.get(kept_from.unwrap_or(0)..removal_start)?);
                kept_from = Some(end);
                standard = Some(value);
            } else if !word.is_empty()
                && !(set && arg.kind != ArgKind::Bracket && word == b"${CMAKE_CXX_FLAGS}")
            {
                keeps_flags = true;
            }
            start = end + 1;
        }
        if let Some(kept_from) = kept_from {
            replacement.extend_from_slice(raw.get(kept_from..)?);
            edits.push(edit(offset..offset + raw.len(), replacement));
        }
        previous = raw.last().copied().or(previous);
    }

    let standard = standard?;
    let insertion_point = view.after_line();
    let separator = view.line_separator(insertion_point);
    let mut commands = b"set(CMAKE_CXX_STANDARD ".to_vec();
    commands.extend_from_slice(standard);
    commands.push(b')');
    commands.extend_from_slice(&separator);
    commands.extend_from_slice(b"set(CMAKE_CXX_STANDARD_REQUIRED ON)");
    if keeps_flags {
        let mut appended = separator;
        appended.extend(commands);
        edits.push(edit(insertion_point..insertion_point, appended));
        Some(edits)
    } else {
        commands.extend(view.command_trivia()?);
        Some(vec![edit(view.command.span.clone(), commands)])
    }
}
