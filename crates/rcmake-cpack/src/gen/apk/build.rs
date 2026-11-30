//! Compile the resources with `aapt2`, the Java sources with `javac`, and the
//! bytecode with `d8`.

use std::path::{Path, PathBuf};

use rcmake_base::{BString, ByteSlice, truth, version};
use rcmake_host::WriteMode;
use rcmake_host::path::{from_native_cmake, to_native};

use super::super::installer::is_windows_host;
use super::inputs::{Inputs, Manifest, extract};
use super::sdk::{BuildTools, Jdk, Sdk, image_tool};
use super::{Failure, Session, Tool};

/// Compile the resources and link them into an APK without code.
pub(super) fn link_resources(
    session: &Session<'_>,
    sdk: &Sdk,
    tools: &BuildTools,
    inputs: &Inputs,
    manifest: &Manifest,
) -> Result<PathBuf, Failure> {
    let mut compiled = Vec::new();
    for (index, directory) in inputs.resource_dirs.iter().enumerate() {
        let shown = from_native_cmake(directory);
        if !session.is_dir(directory) {
            return Err(session.fail(
                1161,
                format!(
                    "CPack APK: '{shown}' listed in CPACK_APK_RESOURCE_DIRECTORIES is not a directory."
                ),
            ));
        }
        let zip = session.work.join(format!("resources-{index}.zip"));
        session.run(
            &format!("aapt2 compile of '{shown}'"),
            &Tool::new(tools.aapt2.clone())
                .args(["compile", "--dir"])
                .arg(shown.clone())
                .arg("-o")
                .path(&zip),
            &[],
        )?;
        // A later directory overlays the ones before it.
        if !compiled.is_empty() {
            compiled.push(BString::from("-R"));
        }
        compiled.push(from_native_cmake(&zip));
    }

    let apk = session.work.join("unaligned.apk");
    let mut tool = Tool::new(tools.aapt2.clone())
        .args(["link", "-o"])
        .path(&apk)
        .arg("-I")
        .path(&sdk.android_jar)
        .arg("--manifest")
        .path(&manifest.path)
        .arg("--auto-add-overlay");
    for extension in &inputs.no_compress {
        tool = tool.arg("-0").arg(extension.clone());
    }
    // `aapt2` takes an asset from the first directory that has it, so the
    // directories that override go first.
    for directory in inputs.asset_dirs.iter().rev() {
        if !session.is_dir(directory) {
            return Err(session.fail(
                1188,
                format!(
                    "CPack APK: '{}' listed in CPACK_APK_ASSET_DIRECTORIES is not a directory.",
                    from_native_cmake(directory)
                ),
            ));
        }
        tool = tool.arg("-A").path(directory);
    }
    // These apply only when the manifest leaves the versions out.
    if session.var(b"CPACK_APK_VERSION_CODE").is_empty() {
        tool = tool.args(["--version-code", "1"]);
    }
    if session.var(b"CPACK_APK_VERSION_NAME").is_empty()
        && let Some(version) = session.truthy(b"CPACK_PACKAGE_VERSION")
    {
        tool = tool.arg("--version-name").arg(version);
    }
    // `R.java` lets the sources use the resources. The code of an Android
    // archive uses an `R` class of its own package, which it does not ship.
    if !compiled.is_empty()
        && (!inputs.java_sources.is_empty() || !manifest.extra_packages.is_empty())
    {
        let generated = session.work.join("gen");
        session.host.create_dir_all(&generated)?;
        tool = tool.arg("--java").path(&generated);
        if !manifest.extra_packages.is_empty() {
            let packages: Vec<&[u8]> = manifest
                .extra_packages
                .iter()
                .map(|package| package.as_slice())
                .collect();
            tool = tool.arg("--extra-packages").arg(packages.join(&b':'));
        }
    }
    // Without a target API level, Android takes the minimum one. As Gradle
    // does, default it to the compile API level.
    let level: Vec<u8> = sdk
        .compile_sdk
        .iter()
        .copied()
        .take_while(u8::is_ascii_digit)
        .collect();
    if !level.is_empty() {
        tool = tool.arg("--target-sdk-version").arg(level);
    }
    tool = tool
        .args(session.list(b"CPACK_APK_AAPT2_LINK_EXTRA_OPTIONS"))
        .args(compiled);
    session.run("aapt2 link", &tool, &[])?;
    Ok(apk)
}

/// Run a Java tool of the JDK with `JAVA_HOME` set.
pub(super) fn run_java(
    session: &Session<'_>,
    jdk: &Jdk,
    description: &str,
    tool: &Tool,
) -> Result<(), Failure> {
    session.run(description, tool, &[("JAVA_HOME", &jdk.home_value())])
}

/// Build a system image from the Java library of the Android platform, as the
/// Android Gradle plugin does, so that `javac` checks calls against it.
fn system_image(session: &Session<'_>, sdk: &Sdk, jdk: &Jdk) -> Result<Option<PathBuf>, Failure> {
    let core = sdk
        .android_jar
        .with_file_name("core-for-system-modules.jar");
    // `javac` reads the image through the file system provider of the JDK.
    let file_system = jdk.home.join("lib/jrt-fs.jar");
    let major = jdk.major.as_ref().filter(|major| !truth::is_off(major));
    let (true, true, Some(major)) = (session.exists(&core), session.exists(&file_system), major)
    else {
        session.debug(
            "No Java system image for the platform, compiling against the Java library of the JDK.",
        );
        return Ok(None);
    };
    let find = |name: &str| {
        let tool = image_tool(session, jdk, name);
        if tool.is_none() {
            session.debug(format_args!(
                "No '{name}', compiling against the Java library of the JDK."
            ));
        }
        tool
    };
    let (Some(jmod), Some(jlink)) = (find("jmod"), find("jlink")) else {
        return Ok(None);
    };
    let Some(javac) = jdk.javac.clone() else {
        return Ok(None);
    };

    let directory = session.work.join("java-system");
    let classes = directory.join("classes");
    extract(session, &core, &classes)?;

    // The image holds one `java.base` module that exports every package.
    let mut module = b"module java.base {\n".to_vec();
    for (entry, is_dir) in session.walk(&classes)? {
        if !is_dir {
            continue;
        }
        let has_classes = session
            .children(&classes.join(to_native(&entry)))
            .iter()
            .any(|(name, _)| name.ends_with(b".class"));
        if has_classes {
            module.extend_from_slice(b"  exports ");
            module.extend(entry.replace("/", "."));
            module.extend_from_slice(b";\n");
        }
    }
    module.extend_from_slice(b"}\n");
    let module_info = directory.join("module-info.java");
    session
        .host
        .write(&module_info, &module, WriteMode::Truncate)?;
    let mut patch = BString::from("java.base=");
    patch.extend(from_native_cmake(&classes).iter());
    run_java(
        session,
        jdk,
        "javac of the Java system module",
        &Tool::new(javac)
            .args(["--system", "none", "--patch-module"])
            .arg(patch)
            .arg("-d")
            .path(&classes)
            .path(&module_info),
    )?;

    // `jlink` requires its own module version and a target platform.
    let jmods = directory.join("jmods");
    session.host.create_dir_all(&jmods)?;
    run_java(
        session,
        jdk,
        "jmod of the Java system module",
        &Tool::new(jmod)
            .args(["create", "--module-version"])
            .arg(major.clone())
            .args(["--target-platform", "linux-amd64", "--class-path"])
            .path(&classes)
            .path(&jmods.join("java.base.jmod")),
    )?;
    let image = directory.join("image");
    run_java(
        session,
        jdk,
        "jlink of the Java system image",
        &Tool::new(jlink)
            .arg("--module-path")
            .path(&jmods)
            .args([
                "--add-modules",
                "java.base",
                "--disable-plugin",
                "system-modules",
                "--output",
            ])
            .path(&image),
    )?;
    session.copy_file(&file_system, &image.join("lib/jrt-fs.jar"))?;
    Ok(Some(image))
}

/// The Java release options in `CPACK_APK_JAVAC_EXTRA_OPTIONS`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Release {
    release: BString,
    source: BString,
    target: BString,
}

fn release_options(options: &[BString]) -> Release {
    let mut found = Release::default();
    let mut options = options.iter().peekable();
    while let Some(option) = options.next() {
        let Some(name) = option.strip_prefix(b"-") else {
            continue;
        };
        let name = name.strip_prefix(b"-").unwrap_or(name);
        let (name, value) = match name.split_once_str("=") {
            Some((name, value)) => (name, Some(value.into())),
            None => (name, None),
        };
        let slot = match name {
            b"release" => &mut found.release,
            b"source" => &mut found.source,
            b"target" => &mut found.target,
            _ => continue,
        };
        match value {
            Some(value) => *slot = value,
            // Without `=`, only the forms that `javac` knows take the next option.
            None if option != "-release" && options.peek().is_some() => {
                *slot = options.next().cloned().unwrap_or_default();
            }
            None => {}
        }
    }
    found
}

/// `^(1\.)?[0-8]$`.
fn before_java_9(release: &[u8]) -> bool {
    matches!(
        release.strip_prefix(b"1.").unwrap_or(release),
        [b'0'..=b'8']
    )
}

fn forward_slashes(path: &[u8]) -> Vec<u8> {
    path.replace("\\", "/")
}

fn quoted_line(prefix: &str, value: &[u8]) -> Vec<u8> {
    [prefix.as_bytes(), b"\"", &forward_slashes(value), b"\"\n"].concat()
}

/// Compile the Java sources and return all Java archives for `d8`.
pub(super) fn compile_java(
    session: &Session<'_>,
    sdk: &Sdk,
    jdk: &Jdk,
    inputs: &Inputs,
) -> Result<Vec<PathBuf>, Failure> {
    let mut jars = inputs.jars.clone();
    let mut sources = inputs.java_sources.clone();
    let generated = session.work.join("gen");
    for file in session.files(&generated)? {
        if file.ends_with(b".java") {
            sources.push(generated.join(to_native(&file)));
        }
    }
    if sources.is_empty() {
        return Ok(jars);
    }
    let Some(javac) = jdk.javac.clone() else {
        return Err(session.fail(
            1330,
            "CPack APK: 'javac' not found, but there are Java sources to compile.  A JDK is required.",
        ));
    };
    let classes = session.work.join("classes");
    session.host.create_dir_all(&classes)?;

    let separator = if is_windows_host(session.host) {
        b';'
    } else {
        b':'
    };
    let class_path = std::iter::once(&sdk.android_jar)
        .chain(&jars)
        .map(|path| Vec::from(from_native_cmake(path)))
        .collect::<Vec<_>>()
        .join(&separator);
    // The sources can be too long for a command line, so they go to a file.
    // Its arguments are separated by white space, hence the quotes.
    let mut arguments = quoted_line("-classpath ", &class_path);

    // A system image cannot be combined with `--release`, nor used for a
    // release older than 9, where `android.jar` is the boot class path.
    let extra = session.list(b"CPACK_APK_JAVAC_EXTRA_OPTIONS");
    let mut release = release_options(&extra);
    let given = |value: &BString| !truth::is_off(value);
    // Left to itself, `javac` targets the release of the JDK, whose class
    // files the `d8` of older build tools cannot read.
    if !given(&release.release) && !given(&release.source) && !given(&release.target) {
        let version = session
            .cfg
            .get(b"CPACK_APK_JAVA_VERSION")
            .map_or_else(|| BString::from("11"), BString::from);
        if !version.is_empty() {
            for option in ["-source ", "-target "] {
                arguments.extend_from_slice(option.as_bytes());
                arguments.extend_from_slice(&version);
                arguments.push(b'\n');
            }
            release.source = version.clone();
            release.target = version;
        }
    }
    if !given(&release.target) {
        release.target = release.source.clone();
    }
    if given(&release.release) {
        session.debug(format_args!(
            "javac targets release {}, compiling against the Java library of the JDK.",
            release.release
        ));
    } else if before_java_9(&release.target) {
        arguments.extend(quoted_line(
            "-bootclasspath ",
            &from_native_cmake(&sdk.android_jar),
        ));
    } else if let Some(image) = system_image(session, sdk, jdk)? {
        arguments.extend(quoted_line("--system ", &from_native_cmake(&image)));
    }
    for source in &sources {
        arguments.extend(quoted_line("", &from_native_cmake(source)));
    }
    let argument_file = session.work.join("javac-arguments.txt");
    session
        .host
        .write(&argument_file, &arguments, WriteMode::Truncate)?;
    let mut at_file = BString::from("@");
    at_file.extend(from_native_cmake(&argument_file).iter());
    run_java(
        session,
        jdk,
        "javac",
        &Tool::new(javac)
            .arg("-d")
            .path(&classes)
            .args(extra)
            .arg(at_file),
    )?;

    let classes_jar = session.work.join("classes.jar");
    run_java(
        session,
        jdk,
        "jar of the compiled Java sources",
        &Tool::new(jdk.jar.clone())
            .arg("cfM")
            .path(&classes_jar)
            .arg("-C")
            .path(&classes)
            .arg("."),
    )?;
    jars.push(classes_jar);
    Ok(jars)
}

/// Convert the Java archives to Dalvik bytecode and return the `d8` output directory.
pub(super) fn dex(
    session: &Session<'_>,
    sdk: &Sdk,
    tools: &BuildTools,
    jdk: &Jdk,
    jars: &[PathBuf],
    manifest: &Manifest,
) -> Result<PathBuf, Failure> {
    let output = session.work.join("dex");
    if jars.is_empty() {
        return Ok(output);
    }
    session.host.create_dir_all(&output)?;
    let mut tool = Tool::new(tools.d8.clone())
        .arg("--lib")
        .path(&sdk.android_jar)
        .arg("--output")
        .path(&output);
    if let Some(level) = &manifest.min_sdk {
        tool = tool.arg("--min-api").arg(level.clone());
    }
    // `d8` compiles with debug information unless told otherwise, and rejects both.
    let extra = session.list(b"CPACK_APK_D8_EXTRA_OPTIONS");
    if !extra
        .iter()
        .any(|option| option == "--debug" || option == "--release")
    {
        tool = tool.arg("--release");
    }
    // On Windows, `d8` is a batch script with a short command line. Its
    // argument file holds one argument on each line.
    let argument_file = session.work.join("d8-arguments.txt");
    write_lines(session, &argument_file, jars)?;
    let mut at_file = BString::from("@");
    at_file.extend(from_native_cmake(&argument_file).iter());
    run_java(session, jdk, "d8", &tool.args(extra).arg(at_file))?;
    Ok(output)
}

fn write_lines(session: &Session<'_>, file: &Path, paths: &[PathBuf]) -> Result<(), Failure> {
    let mut lines = Vec::new();
    for path in paths {
        lines.extend(from_native_cmake(path).iter());
        lines.push(b'\n');
    }
    session.host.write(file, &lines, WriteMode::Truncate)?;
    Ok(())
}

/// `true` if the build tools are older than version `limit`.
pub(super) fn older_build_tools(sdk: &Sdk, limit: &str) -> bool {
    version::compare(&sdk.build_tools_version, limit.as_bytes()).is_lt()
}

#[cfg(test)]
mod tests {
    use rcmake_base::BString;

    use super::{Release, before_java_9, release_options};

    #[test]
    fn javac_release_options_have_all_forms() {
        let parse = |options: &[&str]| {
            let options: Vec<BString> = options.iter().map(|option| (*option).into()).collect();
            release_options(&options)
        };
        let release = |release: &str, source: &str, target: &str| Release {
            release: release.into(),
            source: source.into(),
            target: target.into(),
        };
        assert_eq!(parse(&["--release", "17"]), release("17", "", ""));
        assert_eq!(parse(&["--release=17"]), release("17", "", ""));
        assert_eq!(
            parse(&["-source", "8", "--target=1.8"]),
            release("", "8", "1.8")
        );
        assert_eq!(
            parse(&["--source", "11", "-target", "11"]),
            release("", "11", "11")
        );
        assert_eq!(parse(&["-release", "9", "-g"]), release("", "", ""));
        assert_eq!(parse(&["-target"]), release("", "", ""));
        for (value, old) in [
            ("8", true),
            ("1.8", true),
            ("1.1", true),
            ("9", false),
            ("11", false),
            ("", false),
        ] {
            assert_eq!(before_java_9(value.as_bytes()), old, "{value}");
        }
    }
}
