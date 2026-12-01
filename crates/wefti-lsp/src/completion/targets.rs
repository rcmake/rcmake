//! Targets that an item of `target_link_libraries()` can name.

use wefti_syntax::{ArgKind, CommandInvocation};

use crate::{LinkTarget, analysis::Document, expression, features::payload};

/// Type of a library when the command does not state one.
pub(crate) const UNSTATED_LIBRARY: &str = "LIBRARY";

/// Return the target argument of `target_link_libraries()` when the cursor is
/// on one of its link items.
pub(crate) fn link_item(doc: &Document, offset: usize) -> Option<&str> {
    let command = doc.command_at(offset)?;
    if command.lower != "target_link_libraries"
        || doc
            .comments()
            .iter()
            .any(|comment| comment.contains(&offset))
    {
        return None;
    }
    let index = command.args.partition_point(|arg| arg.span.end < offset);
    if index == 0 {
        return None;
    }
    if let Some(arg) = command
        .args
        .get(index)
        .filter(|arg| arg.span.start <= offset)
    {
        if arg.kind == ArgKind::Bracket {
            return None;
        }
        // A variable or target reference in the item has its own completions.
        let payload = payload(doc, arg)?;
        let raw = doc.text.get(payload.clone())?;
        let relative = offset.checked_sub(payload.start);
        if expression::expressions(raw)
            .iter()
            .any(|expr| relative.is_some_and(|at| expr.name.start <= at && at <= expr.name.end))
        {
            return None;
        }
    }
    std::str::from_utf8(&command.args.first()?.text).ok()
}

/// Read the link target that `add_library()` or `add_executable()` declares.
///
/// Return `None` for other commands. A custom target cannot be a link item.
pub(crate) fn declared(name: &str, command: &CommandInvocation) -> Option<LinkTarget> {
    let is_library = match command.lower.as_slice() {
        b"add_library" => true,
        b"add_executable" => false,
        _ => return None,
    };
    let arg = |index: usize| {
        command
            .args
            .get(index)
            .map_or(b"".as_slice(), |arg| arg.text.as_slice())
    };
    let alias_of = (arg(1) == b"ALIAS").then(|| String::from_utf8_lossy(arg(2)).into_owned());
    let kind = match arg(1) {
        _ if !is_library => "EXECUTABLE",
        b"STATIC" => "STATIC_LIBRARY",
        b"SHARED" => "SHARED_LIBRARY",
        b"MODULE" => "MODULE_LIBRARY",
        b"OBJECT" => "OBJECT_LIBRARY",
        b"INTERFACE" => "INTERFACE_LIBRARY",
        b"UNKNOWN" => "UNKNOWN_LIBRARY",
        _ => UNSTATED_LIBRARY,
    };
    Some(LinkTarget {
        name: name.to_owned(),
        kind,
        imported: arg(1) == b"IMPORTED" || arg(2) == b"IMPORTED",
        alias_of,
    })
}

/// Describe the target type for the completion list.
pub(crate) fn detail(target: &LinkTarget) -> String {
    match &target.alias_of {
        Some(real) => format!("ALIAS of {real} ({})", target.kind),
        None if target.imported => format!("IMPORTED {}", target.kind),
        None => target.kind.to_owned(),
    }
}

/// Get the LSP completion item kind.
pub(crate) fn completion_kind(target: &LinkTarget) -> usize {
    if target.alias_of.is_some() {
        18 // Reference
    } else if target.imported {
        9 // Module
    } else if target.kind == "INTERFACE_LIBRARY" {
        8 // Interface
    } else {
        7 // Class
    }
}
