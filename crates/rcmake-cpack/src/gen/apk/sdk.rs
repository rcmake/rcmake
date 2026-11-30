//! Find the Android SDK, the Android NDK, and the JDK.

use std::path::{Path, PathBuf};

use rcmake_base::BString;
use rcmake_base::list_ops::natural_cmp;
use rcmake_host::path::{from_native_cmake, to_native};

use super::super::installer::is_windows_host;
use super::{Failure, Session, Tool};

/// The parts of the Android SDK that one packaging run uses.
pub(super) struct Sdk {
    /// `<sdk>`.
    pub(super) root: PathBuf,
    /// Name of the build tools directory, for example `35.0.0`.
    pub(super) build_tools_version: BString,
    /// `<sdk>/build-tools/<version>`.
    pub(super) build_tools: PathBuf,
    /// API level of the platform.
    pub(super) compile_sdk: BString,
    /// `<sdk>/platforms/android-<level>/android.jar`.
    pub(super) android_jar: PathBuf,
}

/// The build tools of the SDK.
pub(super) struct BuildTools {
    pub(super) aapt2: BString,
    pub(super) d8: BString,
    pub(super) zipalign: BString,
    pub(super) apksigner: BString,
}

/// The tools and libraries of the NDK, as far as there are any.
pub(super) struct Ndk {
    /// `llvm-strip` and its first arguments.
    pub(super) strip: Option<Vec<BString>>,
    /// `llvm-readelf` and its first arguments.
    pub(super) readelf: Option<Vec<BString>>,
    /// `<sysroot>/usr/lib`.
    pub(super) sysroot_libraries: Option<PathBuf>,
}

/// The JDK.
pub(super) struct Jdk {
    /// The value of `JAVA_HOME` for the Java tools.
    pub(super) home: PathBuf,
    pub(super) jar: BString,
    pub(super) keytool: BString,
    pub(super) javac: Option<BString>,
    /// Major version that `java -version` reports.
    pub(super) major: Option<BString>,
}

impl Jdk {
    /// The environment changes for a Java tool.
    pub(super) fn home_value(&self) -> BString {
        from_native_cmake(&self.home)
    }
}

/// The directory of the SDK, when one of the candidates holds one.
fn sdk_root(session: &Session<'_>) -> Option<PathBuf> {
    let holds_sdk = |path: &Path| session.is_dir(&path.join("build-tools"));
    // An explicit SDK is used or rejected, never replaced by another one.
    if let Some(explicit) = session.truthy(b"CPACK_APK_SDK_ROOT") {
        let path = session.cwd.join(to_native(explicit));
        return holds_sdk(&path).then(|| session.real_path(&path));
    }
    let mut candidates: Vec<BString> = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|name| session.host.env_get(name.as_bytes()))
        .collect();
    // The NDK usually lives inside the SDK, as <sdk>/ndk/<version> or <sdk>/ndk-bundle.
    let mut ndk_roots = vec![BString::from(session.var(b"CPACK_APK_NDK_ROOT"))];
    ndk_roots.extend(
        ["ANDROID_NDK_ROOT", "ANDROID_NDK_HOME", "ANDROID_NDK"]
            .iter()
            .filter_map(|name| session.host.env_get(name.as_bytes())),
    );
    for ndk in ndk_roots.into_iter().filter(|ndk| !ndk.is_empty()) {
        for suffix in ["/../..", "/.."] {
            let mut candidate = ndk.clone();
            candidate.extend_from_slice(suffix.as_bytes());
            candidates.push(candidate);
        }
    }
    candidates
        .iter()
        .filter(|candidate| !candidate.is_empty())
        .map(|candidate| session.cwd.join(to_native(candidate)))
        .find(|path| holds_sdk(path))
        .map(|path| session.real_path(&path))
}

/// The highest version among the directories in `directory` that `version` accepts.
fn newest_version(
    session: &Session<'_>,
    directory: &Path,
    version: impl Fn(&[u8]) -> Option<&[u8]>,
) -> Option<BString> {
    session
        .children(directory)
        .iter()
        .filter(|(_, is_dir)| *is_dir)
        .filter_map(|(name, _)| version(name).map(BString::from))
        .max_by(|left, right| natural_cmp(left, right, false))
}

/// `^[0-9][0-9.]*$`.
fn dotted_version(name: &[u8]) -> Option<&[u8]> {
    (name.first().is_some_and(u8::is_ascii_digit)
        && name
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'.'))
    .then_some(name)
}

/// `^android-([0-9]+)$`.
fn platform_level(name: &[u8]) -> Option<&[u8]> {
    name.strip_prefix(b"android-")
        .filter(|level| !level.is_empty() && level.iter().all(u8::is_ascii_digit))
}

/// Find the SDK, its build tools, and its platform.
pub(super) fn find_sdk(session: &Session<'_>) -> Result<Sdk, Failure> {
    let Some(root) = sdk_root(session) else {
        if let Some(explicit) = session.truthy(b"CPACK_APK_SDK_ROOT") {
            let explicit = BString::from(explicit);
            return Err(session.fail(
                110,
                format!(
                    "CPack APK: CPACK_APK_SDK_ROOT is set to '{explicit}', which holds no 'build-tools' directory.  Install the build tools with the Android SDK manager."
                ),
            ));
        }
        return Err(session.fail(
            115,
            "CPack APK: Cannot find the Android SDK.  Set CPACK_APK_SDK_ROOT to the SDK root directory, or set the ANDROID_HOME environment variable.",
        ));
    };
    session.debug(format_args!("Android SDK: {}", from_native_cmake(&root)));

    let build_tools_root = root.join("build-tools");
    let build_tools_version = match session.truthy(b"CPACK_APK_BUILD_TOOLS_VERSION") {
        Some(version) => BString::from(version),
        None => newest_version(session, &build_tools_root, dotted_version).ok_or_else(|| {
            session.fail(
                127,
                format!(
                    "CPack APK: No build tools found in '{}'.  Install them with the Android SDK manager or set CPACK_APK_BUILD_TOOLS_VERSION.",
                    from_native_cmake(&build_tools_root)
                ),
            )
        })?,
    };
    let build_tools = build_tools_root.join(to_native(&build_tools_version));
    if !session.is_dir(&build_tools) {
        return Err(session.fail(
            136,
            format!(
                "CPack APK: Android SDK build tools version '{build_tools_version}' not found at '{}'.",
                from_native_cmake(&build_tools)
            ),
        ));
    }
    session.debug(format_args!(
        "Build tools: {}",
        from_native_cmake(&build_tools)
    ));

    let platforms = root.join("platforms");
    let compile_sdk = match session.truthy(b"CPACK_APK_COMPILE_SDK_VERSION") {
        Some(level) => BString::from(level),
        None => newest_version(session, &platforms, platform_level).ok_or_else(|| {
            session.fail(
                148,
                format!(
                    "CPack APK: No platform found in '{}'.  Install one with the Android SDK manager or set CPACK_APK_COMPILE_SDK_VERSION.",
                    from_native_cmake(&platforms)
                ),
            )
        })?,
    };
    let mut platform = BString::from("android-");
    platform.extend_from_slice(&compile_sdk);
    let android_jar = platforms.join(to_native(&platform)).join("android.jar");
    if !session.exists(&android_jar) {
        return Err(session.fail(
            157,
            format!(
                "CPack APK: '{}' not found.  Install the 'platforms;android-{compile_sdk}' SDK package or set CPACK_APK_COMPILE_SDK_VERSION to an installed platform.",
                from_native_cmake(&android_jar)
            ),
        ));
    }
    session.debug(format_args!(
        "android.jar: {}",
        from_native_cmake(&android_jar)
    ));
    Ok(Sdk {
        root,
        build_tools_version,
        build_tools,
        compile_sdk,
        android_jar,
    })
}

/// Find the first of `names` in `dirs`, the way `find_program` does.
fn find_program(session: &Session<'_>, dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    let suffixes: &[&str] = if is_windows_host(session.host) {
        &[".com", ".exe", ""]
    } else {
        &[""]
    };
    names.iter().find_map(|name| {
        dirs.iter().find_map(|dir| {
            suffixes.iter().find_map(|suffix| {
                let mut file = to_native(name.as_bytes()).into_os_string();
                file.push(suffix);
                let path = dir.join(file);
                session.is_file(&path).then_some(path)
            })
        })
    })
}

/// The directories of the `PATH` environment variable.
fn path_directories(session: &Session<'_>) -> Vec<PathBuf> {
    let separator = if is_windows_host(session.host) {
        b';'
    } else {
        b':'
    };
    session.host.env_get(b"PATH").map_or_else(Vec::new, |path| {
        path.split(|byte| *byte == separator)
            .filter(|dir| !dir.is_empty())
            .map(|dir| session.cwd.join(to_native(dir)))
            .collect()
    })
}

/// A tool that an explicit variable names, or the tool found in `dir`.
fn tool_in(session: &Session<'_>, variable: &str, dir: &Path, names: &[&str]) -> Option<BString> {
    if let Some(explicit) = session.truthy(variable.as_bytes()) {
        return Some(explicit.into());
    }
    find_program(session, &[dir.to_owned()], names).map(|path| from_native_cmake(&path))
}

/// Find `aapt2`, `d8`, `zipalign`, and `apksigner`.
pub(super) fn find_tools(session: &Session<'_>, sdk: &Sdk) -> Result<BuildTools, Failure> {
    // `apksigner` and `d8` are wrapper scripts, hence the explicit `.bat` names.
    let find = |variable: &str, names: &[&str]| {
        let variable = format!("CPACK_APK_{variable}_EXECUTABLE");
        tool_in(session, &variable, &sdk.build_tools, names).ok_or_else(|| {
            session.fail(
                183,
                format!(
                    "CPack APK: '{}' not found in '{}'.  Set {variable} to its location.",
                    names.first().copied().unwrap_or_default(),
                    from_native_cmake(&sdk.build_tools)
                ),
            )
        })
    };
    Ok(BuildTools {
        aapt2: find("AAPT2", &["aapt2"])?,
        d8: find("D8", &["d8", "d8.bat"])?,
        zipalign: find("ZIPALIGN", &["zipalign"])?,
        apksigner: find("APKSIGNER", &["apksigner", "apksigner.bat"])?,
    })
}

/// A rooted path without a drive is a full path in a test host on Windows.
fn is_full(path: &Path) -> bool {
    path.is_absolute() || path.has_root()
}

/// A tool set in `variable` is used or rejected. Otherwise take the `tool` of an NDK.
fn ndk_tool(
    session: &Session<'_>,
    ndk_roots: &[BString],
    variable: &str,
    tool: &str,
) -> Result<Option<Vec<BString>>, Failure> {
    if let Some(value) = session.truthy(variable.as_bytes()) {
        let mut command = Session::split(value);
        let Some(first) = command.first_mut() else {
            return Ok(None);
        };
        let mut path = to_native(first);
        if !is_full(&path) {
            let name = String::from_utf8_lossy(first).into_owned();
            if let Some(found) = find_program(session, &path_directories(session), &[&name]) {
                path = found;
                *first = from_native_cmake(&path);
            }
        }
        if !is_full(&path) || !session.is_file(&path) {
            return Err(session.fail(
                217,
                format!("CPack APK: {variable} is set to '{first}', which does not exist."),
            ));
        }
        return Ok(Some(command));
    }
    for ndk in ndk_roots.iter().filter(|ndk| !ndk.is_empty()) {
        let prebuilt = session
            .cwd
            .join(to_native(ndk))
            .join("toolchains/llvm/prebuilt");
        let exe = format!("{tool}.exe");
        let found = session.children(&prebuilt).iter().find_map(|(host, _)| {
            let bin = prebuilt.join(to_native(host)).join("bin");
            [tool, exe.as_str()]
                .iter()
                .map(|name| bin.join(name))
                .find(|path| session.is_file(path))
        });
        if let Some(path) = found {
            return Ok(Some(vec![from_native_cmake(&path)]));
        }
    }
    Ok(None)
}

/// Find `llvm-strip`, `llvm-readelf`, and the sysroot libraries.
pub(super) fn find_ndk(session: &Session<'_>, sdk: &Sdk) -> Result<Ndk, Failure> {
    let mut roots = vec![BString::from(session.var(b"CPACK_APK_NDK_ROOT"))];
    roots.extend(
        ["ANDROID_NDK_ROOT", "ANDROID_NDK_HOME", "ANDROID_NDK"]
            .iter()
            .filter_map(|name| session.env_path(name)),
    );
    let installed = sdk.root.join("ndk");
    if let Some(version) = newest_version(session, &installed, dotted_version) {
        roots.push(from_native_cmake(&installed.join(to_native(&version))));
    }
    roots.push(from_native_cmake(&sdk.root.join("ndk-bundle")));

    let strip = ndk_tool(session, &roots, "CPACK_APK_STRIP_EXECUTABLE", "llvm-strip")?;
    let show = |tool: &Option<Vec<BString>>| {
        tool.as_deref()
            .map(rcmake_base::list::join)
            .unwrap_or_default()
    };
    session.debug(format_args!("Strip: {}", show(&strip)));
    let readelf = ndk_tool(session, &roots, "CPACK_READELF_EXECUTABLE", "llvm-readelf")?;
    session.debug(format_args!("Readelf: {}", show(&readelf)));

    // The `llvm-strip` and `llvm-readelf` of an NDK sit next to its sysroot.
    let mut sysroots = Vec::new();
    for ndk in roots.iter().filter(|ndk| !ndk.is_empty()) {
        let prebuilt = session
            .cwd
            .join(to_native(ndk))
            .join("toolchains/llvm/prebuilt");
        sysroots.extend(
            session
                .children(&prebuilt)
                .iter()
                .map(|(host, _)| prebuilt.join(to_native(host)).join("sysroot")),
        );
    }
    for command in [&strip, &readelf].into_iter().flatten() {
        if let Some(bin) = command
            .first()
            .and_then(|tool| to_native(tool).parent().map(Path::to_owned))
            .filter(|bin| is_full(bin))
        {
            sysroots.push(bin.join("../sysroot"));
        }
    }
    let sysroot_libraries = sysroots
        .into_iter()
        .map(|sysroot| sysroot.join("usr/lib"))
        .find(|libraries| session.is_dir(libraries));
    session.debug(format_args!(
        "NDK sysroot libraries: {}",
        sysroot_libraries
            .as_deref()
            .map(from_native_cmake)
            .unwrap_or_default()
    ));
    Ok(Ndk {
        strip,
        readelf,
        sysroot_libraries,
    })
}

/// The explicit JDK, then `JAVA_HOME`, then the macOS default, then `javac` on `PATH`.
fn java_home(session: &Session<'_>) -> Result<Option<PathBuf>, Failure> {
    if let Some(explicit) = session.truthy(b"CPACK_APK_JAVA_HOME") {
        // The tools run in the work directory.
        let home = session.existing_path(explicit, 287);
        return Ok(Some(session.cwd.join(to_native(&home))));
    }
    let mut home = None;
    if let Some(value) = session.env_path("JAVA_HOME") {
        home = (!value.is_empty()).then(|| session.cwd.join(to_native(&value)));
    } else if session.host.system().sysname == b"Darwin"
        && session.exists(Path::new("/usr/libexec/java_home"))
    {
        let finished = session.execute(
            &Tool::new("/usr/libexec/java_home"),
            &session.cwd,
            session.environment(&[]),
            false,
        )?;
        let value = finished.stdout.trim_ascii_end();
        home = (!value.is_empty()).then(|| session.cwd.join(to_native(value)));
    }
    if let Some(home) = home.filter(|home| session.is_dir(home)) {
        return Ok(Some(home));
    }
    // `javac` on the `PATH` may be a link into the JDK. Unlike `java`, it cannot
    // belong to a Java runtime that lacks the other tools.
    Ok(
        find_program(session, &path_directories(session), &["javac"])
            .and_then(|javac| home_of(session, &javac)),
    )
}

/// The directory two levels above the file that `tool` links to.
fn home_of(session: &Session<'_>, tool: &Path) -> Option<PathBuf> {
    session
        .real_path(tool)
        .parent()
        .and_then(Path::parent)
        .map(Path::to_owned)
}

/// The major version in the output of `java -version`.
fn java_major(output: &[u8]) -> Option<BString> {
    use rcmake_base::ByteSlice;
    [
        "java version \"",
        "openjdk version \"",
        "java full version \"kaffe-",
    ]
    .iter()
    .find_map(|prefix| {
        let start = output.find(prefix)? + prefix.len();
        let major: Vec<u8> = output
            .get(start..)?
            .iter()
            .copied()
            .take_while(u8::is_ascii_digit)
            .collect();
        (!major.is_empty()).then(|| major.into())
    })
}

/// Find the JDK and its tools.
pub(super) fn find_jdk(session: &Session<'_>) -> Result<Jdk, Failure> {
    use rcmake_base::ByteSlice;
    let home = java_home(session)?;
    // The search order of the `FindJava` module.
    let mut dirs: Vec<PathBuf> = home.iter().map(|home| home.join("bin")).collect();
    dirs.extend(path_directories(session));
    dirs.extend(
        [
            "/usr/bin",
            "/usr/lib/java/bin",
            "/usr/share/java/bin",
            "/usr/local/java/bin",
            "/usr/local/java/share/bin",
        ]
        .iter()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute()),
    );
    let java_tool = |variable: &str, name: &str| {
        session
            .truthy(variable.as_bytes())
            .map(|value| session.cwd.join(to_native(value)))
            .or_else(|| find_program(session, &dirs, &[name]))
    };
    let mut java = java_tool("Java_JAVA_EXECUTABLE", "java");
    let mut major = None;
    if let Some(path) = &java {
        let finished = session.execute(
            &Tool::new(from_native_cmake(path)).arg("-version"),
            &session.cwd,
            session.environment(&[]),
            true,
        )?;
        if finished.success() {
            major = java_major(&finished.stdout);
        } else if finished
            .stdout
            .contains_str("Unable to locate a Java Runtime")
            || finished
                .stdout
                .contains_str("No Java runtime present, requesting install")
        {
            // macOS has a `java` stub that only reports that there is no Java.
            java = None;
        }
    }
    let Some(java) = java else {
        return Err(session.fail(
            321,
            "CPack APK: No Java runtime found.  The Android build tools 'd8' and 'apksigner' require a JDK.  Set the JAVA_HOME environment variable or CPACK_APK_JAVA_HOME.",
        ));
    };
    let javac = java_tool("Java_JAVAC_EXECUTABLE", "javac").map(|path| from_native_cmake(&path));
    let home = home.or_else(|| home_of(session, &java)).unwrap_or_default();
    session.debug(format_args!("JAVA_HOME: {}", from_native_cmake(&home)));

    let bin = home.join("bin");
    let find = |name: &str| {
        let variable = format!("CPACK_APK_{}_EXECUTABLE", name.to_ascii_uppercase());
        tool_in(session, &variable, &bin, &[name]).ok_or_else(|| {
            session.fail(
                344,
                format!(
                    "CPack APK: '{name}' not found in '{}'.  A JDK is required to build an APK.",
                    from_native_cmake(&bin)
                ),
            )
        })
    };
    let jar = find("jar")?;
    let keytool = find("keytool")?;
    Ok(Jdk {
        home,
        jar,
        keytool,
        javac,
        major,
    })
}

/// The `jmod` or `jlink` of the JDK.
pub(super) fn image_tool(session: &Session<'_>, jdk: &Jdk, name: &str) -> Option<BString> {
    let variable = format!("CPACK_APK_{}_EXECUTABLE", name.to_ascii_uppercase());
    tool_in(session, &variable, &jdk.home.join("bin"), &[name])
}
