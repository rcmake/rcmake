use std::path::{Path, PathBuf};

use wefti_host::{FileKind, Follow, Host, path::to_native};
use wefti_language_tools::{
    discovery::normalize_lexical,
    explain::{PackageTraceSummary, read_package_summaries},
};
use wefti_syntax::CommandInvocation;

use crate::{analysis::Document, features::payload};

pub(crate) const PACKAGE_TRACE: &str = "CMakeFiles/wefti/find-trace.v1.json";

fn existing_file(host: &dyn Host, path: &Path) -> bool {
    path.is_absolute()
        && host
            .metadata(path, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
}

pub(crate) fn file_identity(host: &dyn Host, path: &Path) -> PathBuf {
    host.canonicalize(path)
        .unwrap_or_else(|_| normalize_lexical(path))
}

fn cache_home_matches(host: &dyn Host, build: &Path, root: &Path) -> Option<bool> {
    let bytes = host
        .read_regular(&build.join("CMakeCache.txt"), 4 * 1024 * 1024)
        .ok()?;
    let home = bytes
        .rsplit(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"CMAKE_HOME_DIRECTORY:INTERNAL="))?;
    let home = to_native(home.strip_suffix(b"\r").unwrap_or(home));
    Some(
        home.is_absolute()
            && host
                .canonicalize_fresh(&home)
                .is_ok_and(|home| home == root),
    )
}

pub(crate) fn package_trace(
    host: &dyn Host,
    build: &Path,
    root: &Path,
) -> Option<PackageTraceSummary> {
    let build = host.canonicalize_fresh(build).ok()?;
    let root = host.canonicalize_fresh(root).ok()?;
    let trace = read_package_summaries(host, &build).ok()??;
    let matches = |recorded: &[u8], expected: &Path| {
        let recorded = to_native(recorded);
        recorded.is_absolute()
            && host
                .canonicalize_fresh(&recorded)
                .is_ok_and(|path| path == expected)
    };
    (matches(trace.build.as_deref()?, &build)
        && matches(trace.source.as_deref()?, &root)
        && cache_home_matches(host, &build, &root) != Some(false))
    .then_some(trace)
}

pub(crate) fn package_file(host: &dyn Host, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let real = host.canonicalize_fresh(path).ok()?;
    if !real
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmake") || ext.eq_ignore_ascii_case("cps"))
    {
        return None;
    }
    let spelling = normalize_lexical(path);
    if real != spelling && (!cfg!(windows) || real != host.path_on_disk(&spelling)) {
        return None;
    }
    host.metadata(&real, Follow::No)
        .is_ok_and(|meta| meta.kind == FileKind::File)
        .then_some(real)
}

pub(crate) fn package_at(doc: &Document, offset: usize) -> Option<&CommandInvocation> {
    let command = doc.command_at(offset)?;
    if command.lower == b"find_package" && payload(doc, command.args.first()?)?.contains(&offset) {
        return Some(command);
    }
    None
}

pub(crate) fn module_package(command: &CommandInvocation) -> bool {
    command.lower == b"find_package" && command.args.iter().skip(1).any(|arg| arg.text == b"MODULE")
}

pub(crate) fn literal_component(name: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(name).ok()?;
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name.contains("..")
        || name.contains(['/', '\\', '$', ';', ':', '<', '>', '*', '?', '"', '|'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(name)
}

pub(crate) fn fetch_name(doc: &Document, offset: usize) -> Option<&str> {
    let command = doc.command_at(offset)?;
    let mut arguments = command.args.iter();
    let argument = match command.lower.as_slice() {
        b"fetchcontent_declare"
        | b"fetchcontent_populate"
        | b"fetchcontent_getproperties"
        | b"fetchcontent_setpopulated" => arguments.next(),
        b"fetchcontent_makeavailable" => arguments.find(|arg| arg.span.contains(&offset)),
        _ => None,
    }?;
    payload(doc, argument)?.contains(&offset).then_some(())?;
    literal_component(&argument.text)
}

pub(crate) fn fetch_file(host: &dyn Host, build: &Path, name: &str) -> Option<PathBuf> {
    let build = host.canonicalize_fresh(build).ok()?;
    let deps = build.join("_deps");
    let path = deps
        .join(format!("{}-src", name.to_ascii_lowercase()))
        .join("CMakeLists.txt");
    let base = host.canonicalize_fresh(&deps).ok()?;
    if base == build || !base.starts_with(&build) {
        return None;
    }
    let real = host.canonicalize_fresh(&path).ok()?;
    (real.starts_with(base)
        && host
            .metadata(&real, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::File))
    .then_some(real)
}

pub(crate) fn bundled_file(
    host: &dyn Host,
    modules: &Path,
    doc: &Document,
    offset: usize,
) -> Option<PathBuf> {
    let command = doc.command_at(offset)?;
    let argument = command.args.first()?;
    payload(doc, argument)?.contains(&offset).then_some(())?;
    let name = literal_component(&argument.text)?;
    let file = if module_package(command) {
        format!("Find{name}.cmake")
    } else if command.lower == b"include" && !name.ends_with(".cmake") {
        format!("{name}.cmake")
    } else {
        return None;
    };
    let path = modules.join(file);
    existing_file(host, &path).then_some(path)
}

#[cfg(test)]
mod tests {
    use wefti_host::PureHost;

    use super::*;

    fn test_host() -> PureHost {
        let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        PureHost::new(root.into(), root.join("wefti"))
    }

    #[test]
    fn fetchcontent_rejects_an_external_deps_directory() -> Result<(), Box<dyn std::error::Error>> {
        let host = test_host();
        let root = host.initial_cwd();
        let build = root.join("build");
        let external = root.join("external");
        host.seed_file(&external.join("demo-src/CMakeLists.txt"), b"")?;
        host.create_dir_all(&build)?;
        host.symlink(&external, &build.join("_deps"))?;

        assert_eq!(fetch_file(&host, &build, "demo"), None);
        Ok(())
    }

    #[test]
    fn package_selection_requires_a_direct_cmake_or_cps_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = test_host();
        let root = host.initial_cwd();
        let config = root.join("PkgConfig.CmAkE");
        let cps = root.join("Pkg.CPS");
        let other = root.join("private.env");
        for path in [&config, &cps, &other] {
            host.seed_file(path, b"")?;
        }
        let linked = root.join("AliasConfig.cmake");
        host.symlink(&config, &linked)?;

        assert_eq!(package_file(&host, &config), Some(config));
        assert_eq!(package_file(&host, &cps), Some(cps));
        assert_eq!(package_file(&host, &other), None);
        assert_eq!(package_file(&host, &linked), None);
        Ok(())
    }
}
