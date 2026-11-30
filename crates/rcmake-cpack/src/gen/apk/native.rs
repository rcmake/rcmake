//! Add the bytecode, the native libraries, and all other files to the APK.
//!
//! Entries that `jar -0` adds are stored without compression, so that
//! `zipalign` can align them to memory pages. The others are deflated.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rcmake_base::{BString, ByteSlice};
use rcmake_host::ReadRange;
use rcmake_host::path::{from_native_cmake, to_native};

use super::build::run_java;
use super::inputs::Inputs;
use super::sdk::{Jdk, Ndk};
use super::{Failure, Session, Tool};

const CXX_SHARED: &str = "libc++_shared.so";

/// Match `name` against a pattern in which `*` and `?` are wildcards.
fn wildcard(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    // The pattern position after the last `*`, and the name position it covers.
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                p += 1;
                star = Some((p, n));
            }
            Some(&byte) if byte == b'?' || name.get(n) == Some(&byte) => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((after, covered)) = star else {
                    return false;
                };
                p = after;
                n = covered + 1;
                star = Some((after, n));
            }
        }
    }
    pattern
        .get(p..)
        .is_some_and(|rest| rest.iter().all(|byte| *byte == b'*'))
}

/// `true` if the output of `readelf -d` lists the shared C++ runtime as needed.
fn needs_cxx_shared(output: &[u8]) -> bool {
    output.lines().any(|line| {
        line.find("(NEEDED)").is_some_and(|at| {
            line.get(at..)
                .is_some_and(|rest| rest.contains_str("[libc++_shared.so]"))
        })
    })
}

/// The NDK target directory of an Android ABI.
fn triple(abi: &[u8]) -> Option<&'static str> {
    match abi {
        b"arm64-v8a" => Some("aarch64-linux-android"),
        b"armeabi-v7a" => Some("arm-linux-androideabi"),
        b"x86" => Some("i686-linux-android"),
        b"x86_64" => Some("x86_64-linux-android"),
        b"riscv64" => Some("riscv64-linux-android"),
        _ => None,
    }
}

/// `<abi>` of a path `lib/<abi>/<name>.so`.
fn library_abi(path: &[u8]) -> Option<&[u8]> {
    let mut parts = path.strip_prefix(b"lib/")?.split(|byte| *byte == b'/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(abi), Some(name), None) if !abi.is_empty() && name.ends_with(b".so") => Some(abi),
        _ => None,
    }
}

/// The extension of a file name from its last dot.
fn extension(path: &[u8]) -> &[u8] {
    let name = path.rsplit_str("/").next().unwrap_or(path);
    name.rfind_byte(b'.')
        .and_then(|dot| name.get(dot..))
        .unwrap_or_default()
}

struct Layout<'a, 'h> {
    session: &'a Session<'h>,
    ndk: &'a Ndk,
    deflated: PathBuf,
    stored: PathBuf,
    no_compress: &'a [BString],
    keep_symbols: Vec<BString>,
    /// ABIs whose libraries are linked to the shared C++ runtime.
    cxx_abis: Vec<BString>,
    /// Libraries that no `readelf` could check.
    unchecked: Vec<BString>,
    /// Libraries that no `llvm-strip` could strip.
    unstripped: Vec<BString>,
}

impl Layout<'_, '_> {
    /// The directory for an entry with this extension.
    fn directory(&self, extension: &[u8]) -> &Path {
        if self.no_compress.iter().any(|stored| stored == extension) {
            &self.stored
        } else {
            &self.deflated
        }
    }

    fn library_destination(&self, abi: &[u8], name: &[u8]) -> PathBuf {
        self.directory(b".so")
            .join("lib")
            .join(to_native(abi))
            .join(to_native(name))
    }

    fn is_elf(&self, path: &Path) -> Result<bool, Failure> {
        let magic = self.session.host.read(
            path,
            ReadRange::Slice {
                offset: 0,
                len: Some(4),
            },
        )?;
        Ok(magic == b"\x7fELF")
    }

    /// Note the ABI of a library linked to the shared C++ runtime.
    fn check_runtime(&mut self, source: &Path, abi: &[u8]) -> Result<(), Failure> {
        let session = self.session;
        let Some(readelf) = &self.ndk.readelf else {
            self.unchecked.push(from_native_cmake(source));
            return Ok(());
        };
        let tool = Tool::from_list(readelf).arg("-d").path(source);
        session.debug(format_args!("Running readelf: {}", tool.text()));
        let finished = session.execute(&tool, &session.cwd, session.environment(&[]), false)?;
        if !finished.success() {
            session.warn(
                1501,
                format!(
                    "CPack APK: Unable to read the dynamic section of '{}'.\nCommand: {}\n{}",
                    from_native_cmake(source),
                    tool.text(),
                    finished.stderr
                ),
            );
        } else if needs_cxx_shared(&finished.stdout) {
            let abi = BString::from(abi);
            if !self.cxx_abis.contains(&abi) {
                self.cxx_abis.push(abi);
            }
        }
        Ok(())
    }

    /// Copy a native library without its debug symbols, as the Android Gradle
    /// plugin does. Files that are not ELF are copied as they are.
    fn library(&mut self, source: &Path, abi: &[u8], name: &[u8]) -> Result<(), Failure> {
        let session = self.session;
        let destination = self.library_destination(abi, name);
        if let Some(parent) = destination.parent() {
            session.host.create_dir_all(parent)?;
        }
        let mut strip = !self
            .keep_symbols
            .iter()
            .any(|pattern| wildcard(pattern, name));
        if !self.is_elf(source)? {
            strip = false;
        } else if name != CXX_SHARED.as_bytes() {
            self.check_runtime(source, abi)?;
        }
        if strip {
            let Some(command) = &self.ndk.strip else {
                self.unstripped.push(from_native_cmake(source));
                return session.copy_file(source, &destination);
            };
            crate::stage::clear_output_file(session.host, &destination)?;
            let tool = Tool::from_list(command)
                .args(["--strip-unneeded", "-o"])
                .path(&destination)
                .path(source);
            session.debug(format_args!("Running strip: {}", tool.text()));
            let finished = session.execute(&tool, &session.cwd, session.environment(&[]), true)?;
            if finished.success() {
                return Ok(());
            }
            session.warn(
                1525,
                format!(
                    "CPack APK: Unable to strip '{}', packaging it as it is.\nCommand: {}\n{}",
                    from_native_cmake(source),
                    tool.text(),
                    finished.stdout
                ),
            );
        }
        session.copy_file(source, &destination)
    }

    /// Package the shared C++ runtime of the NDK for the ABIs that need it.
    fn cxx_runtime(&mut self) -> Result<(), Failure> {
        let mut missing = Vec::new();
        for abi in self.cxx_abis.clone() {
            let packaged = [&self.stored, &self.deflated].iter().any(|directory| {
                self.session
                    .exists(&directory.join("lib").join(to_native(&abi)).join(CXX_SHARED))
            });
            if packaged {
                continue;
            }
            let runtime = self
                .ndk
                .sysroot_libraries
                .as_ref()
                .zip(triple(&abi))
                .map(|(libraries, triple)| libraries.join(triple).join(CXX_SHARED))
                .filter(|runtime| self.session.exists(runtime));
            match runtime {
                Some(runtime) => self.library(&runtime, &abi, CXX_SHARED.as_bytes())?,
                None => missing.push(abi.to_string()),
            }
        }
        if !missing.is_empty() {
            self.session.warn(
                1640,
                format!(
                    "CPack APK: Native libraries for {} are linked to libc++_shared.so, but no Android NDK providing it was found.  Set CPACK_APK_NDK_ROOT, or install libc++_shared.so into lib/<abi>/.",
                    missing.join(", ")
                ),
            );
        }
        Ok(())
    }

    fn report(&self) {
        let lines = |paths: &[BString]| {
            paths
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n  ")
        };
        if !self.unchecked.is_empty() {
            self.session.warn(
                1648,
                format!(
                    "CPack APK: No readelf found, unable to tell whether these native libraries are linked to the shared C++ runtime, libc++_shared.so:\n  {}\nInstall the NDK with the Android SDK manager, or set CPACK_APK_NDK_ROOT or CPACK_READELF_EXECUTABLE.",
                    lines(&self.unchecked)
                ),
            );
        }
        if !self.unstripped.is_empty() {
            self.session.warn(
                1661,
                format!(
                    "CPack APK: No llvm-strip found in the Android NDK, packaging these native libraries without stripping their debug symbols:\n  {}\nInstall the NDK with the Android SDK manager, or set CPACK_APK_NDK_ROOT or CPACK_APK_STRIP_EXECUTABLE.",
                    lines(&self.unstripped)
                ),
            );
        }
    }
}

/// Lay out everything else that goes into the APK and add it with `jar`.
pub(super) fn add_entries(
    session: &Session<'_>,
    ndk: &Ndk,
    jdk: &Jdk,
    inputs: &Inputs,
    dex: &Path,
    apk: &Path,
) -> Result<(), Failure> {
    let mut layout = Layout {
        session,
        ndk,
        deflated: session.work.join("deflated"),
        stored: session.work.join("stored"),
        no_compress: &inputs.no_compress,
        keep_symbols: session.list(b"CPACK_APK_KEEP_DEBUG_SYMBOLS"),
        cxx_abis: Vec::new(),
        unchecked: Vec::new(),
        unstripped: Vec::new(),
    };
    session.host.create_dir_all(&layout.deflated)?;
    session.host.create_dir_all(&layout.stored)?;
    for (name, is_dir) in session.children(dex) {
        if !is_dir && name.ends_with(b".dex") {
            let name = to_native(&name);
            session.copy_file(&dex.join(&name), &layout.deflated.join(&name))?;
        }
    }

    let staged = session.files(&session.staging)?;
    let abi = session.truthy(b"CPACK_APK_ABI").map(BString::from);

    // Android selects the ABI by what the APK holds, so only the ABIs that the
    // application ships code for are taken from its archives. The libraries of
    // the application come later and replace those of the archives.
    let mut abis: BTreeSet<BString> = abi.iter().cloned().collect();
    abis.extend(
        staged
            .iter()
            .filter_map(|path| library_abi(path).map(BString::from)),
    );
    for (library_abi, library) in &inputs.library_natives {
        if !abis.is_empty() && !abis.contains(library_abi) {
            continue;
        }
        let name = library
            .file_name()
            .map(|name| from_native_cmake(Path::new(name)))
            .unwrap_or_default();
        layout.library(library, library_abi, &name)?;
    }

    for file in &staged {
        if inputs.consumed.contains(file) {
            continue;
        }
        // Android needs an ABI directory for each shared library.
        let mut entry = file.clone();
        if let Some(abi) = &abi
            && let Some(name) = file.strip_prefix(b"lib/")
            && !name.contains(&b'/')
            && name.ends_with(b".so")
        {
            entry = [b"lib".as_slice(), abi, name].join(&b'/').into();
        }
        let source = session.staging.join(to_native(file));
        if let Some(abi) = library_abi(&entry) {
            let name = entry.rsplit_str("/").next().unwrap_or_default().to_vec();
            layout.library(&source, abi, &name)?;
            continue;
        }
        let destination = layout.directory(extension(file)).join(to_native(&entry));
        session.copy_file(&source, &destination)?;
    }

    layout.cxx_runtime()?;
    layout.report();

    for (mode, options, directory) in [
        ("deflated", "ufM", &layout.deflated),
        ("stored", "u0fM", &layout.stored),
    ] {
        if session.children(directory).is_empty() {
            continue;
        }
        run_java(
            session,
            jdk,
            &format!("jar update of the {mode} APK entries"),
            &Tool::new(jdk.jar.clone())
                .arg(options)
                .path(apk)
                .arg("-C")
                .path(directory)
                .arg("."),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{extension, library_abi, needs_cxx_shared, wildcard};

    #[test]
    fn keep_symbol_patterns_match_whole_names() {
        for (pattern, name, matches) in [
            ("*.so", "libfoo.so", true),
            ("libke?t*.so", "libkept.so", true),
            ("libke?t*.so", "libstripped.so", false),
            ("lib[a].so", "lib[a].so", true),
            ("lib[a].so", "liba.so", false),
            ("*a*b", "xxaxxbxxb", true),
            ("lib.so", "lib.so.1", false),
            ("*", "", true),
            ("?", "", false),
        ] {
            assert_eq!(
                wildcard(pattern.as_bytes(), name.as_bytes()),
                matches,
                "{pattern} {name}"
            );
        }
    }

    #[test]
    fn library_paths_and_dynamic_sections_are_recognized() {
        assert_eq!(library_abi(b"lib/x86/a.so"), Some(&b"x86"[..]));
        assert_eq!(library_abi(b"lib/a.so"), None);
        assert_eq!(library_abi(b"lib/x86/sub/a.so"), None);
        assert_eq!(library_abi(b"assets/x86/a.so"), None);
        assert_eq!(extension(b"a.b/c"), b"");
        assert_eq!(extension(b"a/lib.so.1"), b".1");
        assert!(needs_cxx_shared(
            b" 0x1 (NEEDED) Shared library: [libc++_shared.so]\n"
        ));
        assert!(!needs_cxx_shared(
            b" 0x1 (NEEDED) Shared library: [libc.so]\n (SONAME) [libc++_shared.so]\n"
        ));
    }
}
