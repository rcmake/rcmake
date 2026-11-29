//! Generator diagnostics written to standard error.

use rcmake_base::{BString, truth};
use rcmake_diag::{DiagCategory, Diagnostic, Effect, Location, MessageKind, RenderOptions};
use rcmake_host::{Host, Stream};
use rcmake_model::{DirId, ProjectModel};

/// Render an author warning for the listfile of directory `dir`.
///
/// CMake issues these warnings for a directory without a call stack, so the
/// location is `in <dir>/CMakeLists.txt:`. The path is relative to the
/// top-level source directory. The result is `None` when developer warnings
/// are off (`-Wno-dev`).
pub(crate) fn author_warning(
    model: &ProjectModel,
    dir: DirId,
    body: impl Into<BString>,
) -> Option<BString> {
    if model
        .definition(DirId::ROOT, b"CMAKE_SUPPRESS_DEVELOPER_WARNINGS")
        .is_some_and(|value| truth::is_on(value))
    {
        return None;
    }
    Some(render_in_directory(
        model,
        dir,
        MessageKind::AuthorWarning,
        DiagCategory::Author,
        body.into(),
    ))
}

/// One deprecation diagnostic (`CMD_DEPRECATED`) for the listfile of a directory.
pub(crate) struct Deprecation {
    /// The rendered diagnostic.
    pub(crate) text: BString,
    /// The diagnostic is an error, so the generate step fails.
    pub(crate) error: bool,
}

/// Render a deprecation diagnostic for the listfile of directory `dir`.
///
/// CMake writes the action of the `CMD_DEPRECATED` diagnostic back to the
/// cache after it reads `-W[no-][error=]deprecated` and the cache:
/// `CMAKE_WARN_DEPRECATED` is `ON` for a warning or an error, and
/// `CMAKE_ERROR_DEPRECATED` is `ON` for an error. The result is `None` when
/// the action is `IGNORE`.
pub(crate) fn deprecation(
    model: &ProjectModel,
    dir: DirId,
    body: impl Into<BString>,
) -> Option<Deprecation> {
    let cached = |name: &[u8]| {
        model
            .cache()
            .get(name)
            .map(|entry| truth::is_on(&entry.value))
    };
    let error = cached(b"CMAKE_ERROR_DEPRECATED") == Some(true);
    if !error && cached(b"CMAKE_WARN_DEPRECATED") == Some(false) {
        return None;
    }
    let kind = if error {
        MessageKind::DeprecationError
    } else {
        MessageKind::DeprecationWarning
    };
    Some(Deprecation {
        text: render_in_directory(model, dir, kind, DiagCategory::Deprecated, body.into()),
        error,
    })
}

/// Render a diagnostic that CMake issues for directory `dir` without a call
/// stack.
///
/// The location is `in <dir>/CMakeLists.txt:`. The path is relative to the
/// top-level source directory.
fn render_in_directory(
    model: &ProjectModel,
    dir: DirId,
    kind: MessageKind,
    category: DiagCategory,
    body: BString,
) -> BString {
    let root = &model.dir(DirId::ROOT).source_dir;
    let source = &model.dir(dir).source_dir;
    let relative = source
        .strip_prefix(root.as_slice())
        .map(|tail| tail.strip_prefix(b"/").unwrap_or(tail));
    let file: Vec<u8> = match relative {
        Some(tail) if !tail.is_empty() => [tail, b"/CMakeLists.txt"].concat(),
        Some(_) => b"CMakeLists.txt".to_vec(),
        None => [source.as_slice(), b"/CMakeLists.txt"].concat(),
    };
    let effect = if matches!(kind, MessageKind::DeprecationError) {
        Effect::SetError
    } else {
        Effect::None
    };
    rcmake_diag::render(
        &Diagnostic {
            annotations: None,
            kind,
            effect,
            category: Some(category),
            policy: None,
            location: Location::FileLine {
                file: file.as_slice().into(),
                line: 0,
            },
            body,
        },
        &RenderOptions::default(),
    )
}

/// Write an author warning for directory `dir` to standard error.
pub(crate) fn emit_author_warning(
    host: &dyn Host,
    model: &ProjectModel,
    dir: DirId,
    body: impl Into<BString>,
) {
    if let Some(text) = author_warning(model, dir, body) {
        host.write_out(Stream::Stderr, &text);
    }
}
