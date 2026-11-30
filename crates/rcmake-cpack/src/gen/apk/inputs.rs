//! Collect what goes into the package: manifest, resources, assets, code, and
//! the parts of the Android archives (`.aar`).

use std::collections::BTreeSet;
use std::path::PathBuf;

use rcmake_archive::{ExtractOptions, extract_archive};
use rcmake_base::BString;
use rcmake_eval::Interp;
use rcmake_host::path::{from_native_cmake, to_native};

use super::manifest::{self, Settings};
use super::{Failure, Session, maven};
use crate::error;

/// Largest manifest file.
const MANIFEST_LIMIT: u64 = 4 * 1024 * 1024;

/// Paths of the staging tree that the build tools use. They are not copied as they are.
#[derive(Default)]
pub(super) struct Consumed {
    files: BTreeSet<BString>,
    /// Directory prefixes with a trailing slash.
    directories: Vec<&'static str>,
}

impl Consumed {
    pub(super) fn contains(&self, path: &[u8]) -> bool {
        self.files.contains(&BString::from(path))
            || self
                .directories
                .iter()
                .any(|dir| path.starts_with(dir.as_bytes()))
    }
}

/// Everything that the later steps package.
pub(super) struct Inputs {
    /// The application manifest.
    pub(super) manifest: PathBuf,
    pub(super) consumed: Consumed,
    /// Resource directories; later ones override earlier ones.
    pub(super) resource_dirs: Vec<PathBuf>,
    /// Asset directories; later ones override earlier ones.
    pub(super) asset_dirs: Vec<PathBuf>,
    pub(super) java_sources: Vec<PathBuf>,
    /// Java archives to convert to Dalvik bytecode.
    pub(super) jars: Vec<PathBuf>,
    /// Manifests of the Android archives.
    pub(super) library_manifests: Vec<PathBuf>,
    /// `jni/<abi>/<name>.so` files of the Android archives, with their ABI.
    pub(super) library_natives: Vec<(BString, PathBuf)>,
    /// Extensions of the files to store without compression.
    pub(super) no_compress: Vec<BString>,
}

/// Collect the inputs. Android archives are unpacked into the work directory.
pub(super) fn collect(session: &Session<'_>, interp: &mut Interp) -> Result<Inputs, Failure> {
    let staging = &session.staging;
    let mut consumed = Consumed::default();

    // The manifest, `res/`, and `assets/` go to the build tools, because
    // `aapt2` adds its own compiled versions of them.
    let mut manifest = session.path_var(b"CPACK_APK_MANIFEST");
    let staged_manifest = staging.join("AndroidManifest.xml");
    if session.exists(&staged_manifest) {
        consumed.files.insert("AndroidManifest.xml".into());
        manifest = manifest.or(Some(staged_manifest));
    }
    let Some(manifest) = manifest else {
        return Err(session.fail(
            418,
            "CPack APK: No AndroidManifest.xml.  Set CPACK_APK_MANIFEST to its location, or install it to the root of the packaging tree.",
        ));
    };
    if !session.exists(&manifest) {
        return Err(session.fail(
            423,
            format!(
                "CPack APK: CPACK_APK_MANIFEST is set to '{}', which does not exist.",
                from_native_cmake(&manifest)
            ),
        ));
    }

    let mut staged_directory = |name: &'static str, prefix: &'static str, variable: &[u8]| {
        let explicit = session.path_list(variable);
        let staged = staging.join(name);
        if !session.is_dir(&staged) {
            return explicit.unwrap_or_default();
        }
        consumed.directories.push(prefix);
        explicit.unwrap_or_else(|| vec![staged])
    };
    let mut resource_dirs = staged_directory("res", "res/", b"CPACK_APK_RESOURCE_DIRECTORIES");
    let mut asset_dirs = staged_directory("assets", "assets/", b"CPACK_APK_ASSET_DIRECTORIES");

    // Staged Java archives are compiled into the bytecode of the APK. An
    // archive below `res/` or `assets/` is data that the application reads.
    let mut archives = session.path_list(b"CPACK_APK_JARS").unwrap_or_default();
    for file in session.files(staging)? {
        if (file.ends_with(b".jar") || file.ends_with(b".aar")) && !consumed.contains(&file) {
            archives.push(staging.join(to_native(&file)));
            consumed.files.insert(file);
        }
    }
    if session.truthy(b"CPACK_APK_MAVEN_DEPENDENCIES").is_some() {
        archives.extend(maven::resolve(session, interp)?);
    }
    // `d8` rejects the classes that it would see twice.
    let mut seen = BTreeSet::new();
    archives.retain(|path| seen.insert(path.clone()));

    let mut jars = Vec::new();
    let mut library_manifests = Vec::new();
    let mut library_resources = Vec::new();
    let mut library_assets = Vec::new();
    let mut library_natives = Vec::new();
    let mut index = 0_usize;
    for archive in archives {
        if !session.exists(&archive) {
            return Err(session.fail(
                478,
                format!(
                    "CPack APK: '{}' listed in CPACK_APK_JARS does not exist.",
                    from_native_cmake(&archive)
                ),
            ));
        }
        if !from_native_cmake(&archive).ends_with(b".aar") {
            jars.push(archive);
            continue;
        }
        // Archives from different directories may share a file name.
        let mut name = std::ffi::OsString::from(format!("{index}-"));
        name.push(archive.file_stem().unwrap_or_default());
        index += 1;
        let directory = session.work.join("aar").join(name);
        extract(session, &archive, &directory)?;

        let classes = directory.join("classes.jar");
        if session.exists(&classes) {
            jars.push(classes);
        }
        let libs = directory.join("libs");
        for (name, _) in session.children(&libs) {
            if name.ends_with(b".jar") {
                jars.push(libs.join(to_native(&name)));
            }
        }
        let library_manifest = directory.join("AndroidManifest.xml");
        if session.exists(&library_manifest) {
            library_manifests.push(library_manifest);
        }
        let resources = directory.join("res");
        if session.is_dir(&resources) {
            library_resources.push(resources);
        }
        let assets = directory.join("assets");
        if session.is_dir(&assets) {
            library_assets.push(assets);
        }
        let jni = directory.join("jni");
        for (abi, is_dir) in session.children(&jni) {
            if !is_dir {
                continue;
            }
            let abi_dir = jni.join(to_native(&abi));
            for (name, _) in session.children(&abi_dir) {
                if name.ends_with(b".so") {
                    library_natives.push((abi.clone(), abi_dir.join(to_native(&name))));
                }
            }
        }
    }

    // The application overrides the resources and assets of its archives.
    resource_dirs.splice(0..0, library_resources);
    asset_dirs.splice(0..0, library_assets);

    let mut java_sources = Vec::new();
    for dir in session
        .path_list(b"CPACK_APK_JAVA_SOURCE_DIRECTORIES")
        .unwrap_or_default()
    {
        if !session.is_dir(&dir) {
            return Err(session.fail(
                519,
                format!(
                    "CPack APK: '{}' listed in CPACK_APK_JAVA_SOURCE_DIRECTORIES is not a directory.",
                    from_native_cmake(&dir)
                ),
            ));
        }
        for file in session.files(&dir)? {
            if file.ends_with(b".java") {
                java_sources.push(dir.join(to_native(&file)));
            }
        }
    }

    // Android maps uncompressed native libraries straight out of the APK.
    let no_compress = if session.defined(b"CPACK_APK_NO_COMPRESS_EXTENSIONS") {
        session.list(b"CPACK_APK_NO_COMPRESS_EXTENSIONS")
    } else {
        vec![".so".into()]
    };

    Ok(Inputs {
        manifest,
        consumed,
        resource_dirs,
        asset_dirs,
        java_sources,
        jars,
        library_manifests,
        library_natives,
        no_compress,
    })
}

/// Unpack a zip archive. Links cannot lead out of `destination`.
pub(super) fn extract(
    session: &Session<'_>,
    archive: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), Failure> {
    session.host.create_dir_all(destination)?;
    let options = ExtractOptions {
        destination: destination.to_owned(),
        ..ExtractOptions::default()
    };
    extract_archive(session.host, archive, options.with_confined_links()).map_err(|err| {
        Failure::Cpack(error(format!(
            "CPack APK: Cannot extract '{}': {err}",
            from_native_cmake(archive)
        )))
    })?;
    Ok(())
}

/// The edited and merged manifest in the work directory.
pub(super) struct Manifest {
    pub(super) path: PathBuf,
    /// The minimum API level that `d8` compiles for.
    pub(super) min_sdk: Option<BString>,
    /// Packages of the Android archives that need an `R` class.
    pub(super) extra_packages: Vec<BString>,
}

/// Edit the application manifest, merge the archive manifests, and write the result.
pub(super) fn write_manifest(session: &Session<'_>, inputs: &Inputs) -> Result<Manifest, Failure> {
    let application = session.read(&inputs.manifest, MANIFEST_LIMIT)?;
    let libraries = inputs
        .library_manifests
        .iter()
        .map(|path| session.read(path, MANIFEST_LIMIT))
        .collect::<Result<Vec<_>, _>>()?;
    let version = |name: &[u8]| {
        session
            .cfg
            .get(name)
            .filter(|value| !value.is_empty())
            .map(BString::from)
    };
    let settings = Settings {
        display_path: from_native_cmake(&inputs.manifest),
        package: version(b"CPACK_APK_PACKAGE"),
        placeholders: session.list(b"CPACK_APK_MANIFEST_PLACEHOLDERS"),
        version_code: version(b"CPACK_APK_VERSION_CODE"),
        version_name: version(b"CPACK_APK_VERSION_NAME"),
        min_sdk: version(b"CPACK_APK_MIN_SDK_VERSION"),
        target_sdk: version(b"CPACK_APK_TARGET_SDK_VERSION"),
    };
    let merged = manifest::process(&application, &libraries, &settings)
        .map_err(|err| session.fail(err.line, err.message))?;
    let path = session.work.join("AndroidManifest.xml");
    session
        .host
        .write(&path, &merged.content, rcmake_host::WriteMode::Truncate)?;
    session.debug(format_args!("Manifest: {}", from_native_cmake(&path)));
    Ok(Manifest {
        path,
        min_sdk: merged.min_sdk,
        extra_packages: merged.library_packages,
    })
}
