use std::path::{Path, PathBuf};

use wefti_base::{BString, path_lex::cmake_style_windows};
use wefti_diag::{Effect, MessageKind};
use wefti_eval::Cx;
use wefti_host::path;

pub(super) struct SearchTrace {
    body: Option<BString>,
    candidates: Vec<BString>,
}

impl SearchTrace {
    pub(super) fn new(cx: &Cx<'_>, name: &[u8]) -> Self {
        let enabled = cx.find_package_debug(name);
        Self {
            body: enabled.then(BString::default),
            candidates: Vec::new(),
        }
    }

    pub(super) fn section<'a>(
        &mut self,
        heading: &[u8],
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) {
        if let Some(body) = &mut self.body {
            body.extend_from_slice(heading);
            body.push(b'\n');
            let mut paths = paths.into_iter().peekable();
            if paths.peek().is_none() {
                body.extend_from_slice(b"  none\n");
            } else {
                for path in paths {
                    append_path(body, &path::from_native_cmake(path));
                }
            }
        }
    }

    pub(super) fn heading(&mut self, heading: &[u8]) {
        if let Some(body) = &mut self.body {
            body.extend_from_slice(heading);
            body.push(b'\n');
        }
    }

    pub(super) fn candidate(&mut self, dir: &Path, filename: &Path) {
        if self.body.is_some() {
            self.candidates
                .push(path::from_native_cmake(&dir.join(filename)));
        }
    }

    pub(super) fn module(&mut self, name: &[u8], paths: &[PathBuf], found: Option<&Path>) {
        let heading = super::cat(&[
            b"find_package considered the following paths for ",
            name,
            b":",
        ]);
        if paths.is_empty() {
            self.heading(&heading);
        } else {
            self.section(&heading, paths);
        }
        let found = found.map(path::from_native_cmake);
        self.result(found.as_ref().map(|value| value.as_slice()));
    }

    pub(super) fn module_not_found(&mut self, found_var: &[u8]) {
        if let Some(body) = &mut self.body {
            body.extend_from_slice(&super::cat(&[
                b"The module is considered not found due to ",
                found_var,
                b" being FALSE.",
            ]));
        }
    }

    pub(super) fn config(&mut self, name: &[u8], found: Option<&[u8]>, direct: bool) {
        if let Some(body) = &mut self.body {
            if !direct {
                body.extend_from_slice(&super::cat(&[
                    b"find_package considered the following locations for ",
                    name,
                    b"'s Config module:\n",
                ]));
            }
            for path in self.candidates.drain(..) {
                append_path(body, &path);
            }
        }
        if !direct {
            self.result(found);
        }
    }

    fn result(&mut self, found: Option<&[u8]>) {
        if let Some(body) = &mut self.body {
            if let Some(file) = found {
                body.extend_from_slice(b"The file was found at\n");
                append_path(body, file);
            } else {
                body.extend_from_slice(b"The file was not found.\n");
            }
        }
    }

    pub(super) fn emit(self, cx: &mut Cx<'_>) {
        if let Some(body) = self.body.filter(|body| !body.is_empty()) {
            cx.issue(MessageKind::Log, Effect::None, None, body);
        }
    }
}

fn append_path(body: &mut BString, path: &[u8]) {
    body.extend_from_slice(b"  ");
    let normalized = normalize_trace_path(path, cfg!(windows));
    body.extend_from_slice(&normalized);
    body.push(b'\n');
}

fn normalize_trace_path(path: &[u8], windows: bool) -> BString {
    if windows {
        cmake_style_windows(path)
    } else {
        path.into()
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_trace_path;

    #[test]
    fn normalizes_windows_separators_at_trace_boundary() {
        assert_eq!(
            normalize_trace_path(br"D:/work/pkgRedirects\SearchPathsConfig.cmake", true),
            "D:/work/pkgRedirects/SearchPathsConfig.cmake"
        );
        assert_eq!(
            normalize_trace_path(br"D:\work\Modules\FindFoo.cmake", true),
            "D:/work/Modules/FindFoo.cmake"
        );
        assert_eq!(
            normalize_trace_path(br"/unix/dir\with\backslash/FindFoo.cmake", false),
            r"/unix/dir\with\backslash/FindFoo.cmake"
        );
    }
}
