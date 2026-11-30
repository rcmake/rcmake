//! `PureHost` tests of the `APK` generator. A command handler stands in for the
//! Android SDK, the NDK, and the JDK. The cases follow `Tests/RunCMake/CPack_APK`
//! of CMake 4.5.1 and each error of its modules.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rcmake_archive::{ArchiveFormat, CreateOptions, create_archive};
use rcmake_base::hash::HashAlgo;
use rcmake_base::{BString, ByteSlice};
use rcmake_host::path::{from_native_cmake, to_native};
use rcmake_host::{
    Follow, Host, HostResult, Input, ProcessResult, PureHost, ReadRange, RunOutput, RunRequest,
    Stream, SystemInfo,
};

use crate::generators::tests::{package_host, read, success};

/// One tool invocation.
#[derive(Clone, Debug)]
struct Call {
    /// File name of the program.
    tool: String,
    args: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
}

/// What the mock tools saw and how they behave.
#[derive(Default)]
struct Tools {
    calls: Vec<Call>,
    /// The files that `jar` added, by mode and entry name.
    entries: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Files that a tool read, by name.
    argument_files: BTreeMap<String, String>,
    /// Programs that exit with status 1.
    failing: Vec<&'static str>,
}

struct Fixture {
    host: Arc<PureHost>,
    tools: Arc<Mutex<Tools>>,
    root: PathBuf,
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

fn lock(tools: &Mutex<Tools>) -> MutexGuard<'_, Tools> {
    tools.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(path: &Path) -> String {
    from_native_cmake(path).to_string()
}

const MANIFEST: &str = "<manifest package=\"com.example.app\">\n  <uses-sdk android:minSdkVersion=\"24\"/>\n  <application/>\n</manifest>\n";

impl Fixture {
    /// A host with an SDK, a JDK, and a staged manifest.
    fn new() -> Self {
        let host = package_host();
        let root = host.initial_cwd();
        let fixture = Self {
            host,
            tools: Arc::default(),
            root,
        };
        for tool in ["aapt2", "d8", "zipalign", "apksigner"] {
            fixture.file(&format!("sdk/build-tools/35.0.0/{tool}"), "");
        }
        fixture.file("sdk/platforms/android-35/android.jar", "android");
        for tool in ["java", "javac", "jar", "keytool", "jmod", "jlink"] {
            fixture.file(&format!("jdk/bin/{tool}"), "");
        }
        fixture.dir("home");
        fixture.file("payload/AndroidManifest.xml", MANIFEST);
        fixture.env("JAVA_HOME", "jdk");
        fixture.env("HOME", "home");
        fixture.install_handler();
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn at(&self, relative: &str) -> String {
        text(&self.path(relative))
    }

    fn work(&self, relative: &str) -> String {
        self.at(&format!("_CPack_Packages/APK/Sample.apkbuild/{relative}"))
    }

    fn dir(&self, relative: &str) {
        let _ = self.host.create_dir_all(&self.path(relative));
    }

    fn file(&self, relative: &str, content: impl AsRef<[u8]>) {
        let _ = self.host.seed_file(&self.path(relative), content.as_ref());
    }

    fn remove(&self, relative: &str) {
        let path = self.path(relative);
        if self.host.remove_dir_all(&path).is_err() {
            let _ = self.host.remove_file(&path);
        }
    }

    /// Set an environment variable to a path below the fixture root.
    fn env(&self, name: &str, relative: &str) {
        self.host
            .env_set(name.as_bytes(), Some(self.at(relative).as_bytes()));
    }

    fn unset_env(&self, name: &str) {
        self.host.env_set(name.as_bytes(), None);
    }

    /// Create the zip file `name` with these entries.
    fn zip(&self, name: &str, entries: &[(&str, &[u8])]) -> Vec<u8> {
        let contents = self.path(&format!("zip-contents/{name}"));
        let mut inputs: Vec<PathBuf> = Vec::new();
        for (entry, content) in entries {
            let _ = self.host.seed_file(&contents.join(entry), content);
            let top = PathBuf::from(entry.split('/').next().unwrap_or(entry));
            if !inputs.contains(&top) {
                inputs.push(top);
            }
        }
        let output = self.path(name);
        if let Some(parent) = output.parent() {
            let _ = self.host.create_dir_all(parent);
        }
        let options = CreateOptions {
            format: ArchiveFormat::Zip,
            mtime: Some(0),
            compression_level: None,
            verbose: false,
        };
        let result = create_archive(self.host.as_ref(), &output, &contents, &inputs, &options);
        assert!(result.is_ok(), "{result:?}");
        read(self.host.as_ref(), &output)
    }

    fn install_handler(&self) {
        let tools = self.tools.clone();
        let installed = self.host.set_command_handler(move |host, request, _| {
            run_tool(host, &mut lock(&tools), request)
        });
        assert!(installed.is_ok());
    }

    /// Run `cpack` with the extra configuration lines.
    fn run(&self, extra: &str) -> Outcome {
        self.run_staged(&format!(
            "set(CPACK_INSTALLED_DIRECTORIES \"{};/\")\n{extra}",
            self.at("payload")
        ))
    }

    fn run_staged(&self, extra: &str) -> Outcome {
        self.dir("payload");
        let config = format!(
            "set(CPACK_GENERATOR APK)\nset(CPACK_PACKAGE_NAME sample)\nset(CPACK_PACKAGE_VERSION 1.2.3)\nset(CPACK_PACKAGE_FILE_NAME Sample)\nset(CPACK_APK_SDK_ROOT \"{}\")\n{extra}\n",
            self.at("sdk")
        );
        self.file("CPackConfig.cmake", config);
        let argv = ["cpack", "--config", &self.at("CPackConfig.cmake")].map(BString::from);
        let before_out = self.host.stream_bytes(Stream::Stdout).len();
        let before_err = self.host.stream_bytes(Stream::Stderr).len();
        let code = crate::main(&argv, self.host.clone());
        let tail = |stream, skip| {
            String::from_utf8_lossy(
                self.host
                    .stream_bytes(stream)
                    .get(skip..)
                    .unwrap_or_default(),
            )
            .into_owned()
        };
        Outcome {
            code,
            stdout: tail(Stream::Stdout, before_out),
            stderr: tail(Stream::Stderr, before_err),
        }
    }

    fn calls(&self) -> Vec<Call> {
        lock(&self.tools).calls.clone()
    }

    fn calls_of(&self, tool: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.tool == tool)
            .collect()
    }

    fn args_of(&self, tool: &str, index: usize) -> Vec<String> {
        self.calls_of(tool)
            .get(index)
            .map(|call| call.args.clone())
            .unwrap_or_default()
    }

    fn entry(&self, mode: &str, name: &str) -> Option<String> {
        lock(&self.tools)
            .entries
            .get(mode)?
            .get(name)
            .map(|content| String::from_utf8_lossy(content).into_owned())
    }

    fn entry_names(&self, mode: &str) -> Vec<String> {
        lock(&self.tools)
            .entries
            .get(mode)
            .map(|entries| entries.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn argument_file(&self, name: &str) -> String {
        lock(&self.tools)
            .argument_files
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    fn read_work(&self, relative: &str) -> String {
        let path = to_native(self.work(relative).as_bytes());
        String::from_utf8_lossy(&read(self.host.as_ref(), &path)).into_owned()
    }
}

/// The argument after `option`.
fn after<'a>(args: &'a [String], option: &str) -> &'a str {
    args.iter()
        .position(|arg| arg == option)
        .and_then(|at| args.get(at + 1))
        .map_or("", String::as_str)
}

fn write(host: &PureHost, path: &str, content: &[u8]) -> HostResult<()> {
    host.seed_file(&to_native(path.as_bytes()), content)
}

fn load(host: &PureHost, path: &str) -> HostResult<Vec<u8>> {
    host.read(
        &to_native(path.as_bytes()),
        ReadRange::All { limit: 1024 * 1024 },
    )
}

fn tree(
    host: &PureHost,
    dir: &Path,
    prefix: &str,
    found: &mut BTreeMap<String, Vec<u8>>,
) -> HostResult<()> {
    for entry in host.read_dir(dir)? {
        let path = dir.join(to_native(&entry.name));
        let name = format!("{prefix}{}", entry.name);
        if host.metadata(&path, Follow::Yes)?.kind == rcmake_host::FileKind::Dir {
            tree(host, &path, &format!("{name}/"), found)?;
        } else {
            found.insert(name, load(host, &text(&path))?);
        }
    }
    Ok(())
}

fn output(code: i32, stdout: &str, stderr: &str) -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Exited(code)],
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

/// Do what the real tool does with its files.
fn run_tool(host: &PureHost, tools: &mut Tools, request: &RunRequest) -> HostResult<RunOutput> {
    let Some(command) = request.pipeline.first() else {
        return Ok(output(127, "", ""));
    };
    let program = command.program.to_string();
    let tool = program.rsplit('/').next().unwrap_or_default().to_owned();
    let args: Vec<String> = command.args.iter().map(ToString::to_string).collect();
    let env = request
        .env
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    tools.calls.push(Call {
        tool: tool.clone(),
        args: args.clone(),
        cwd: text(&request.cwd),
        env,
    });
    for arg in &args {
        if let Some(file) = arg.strip_prefix('@') {
            let name = file.rsplit('/').next().unwrap_or_default().to_owned();
            let content = String::from_utf8_lossy(&load(host, file)?).into_owned();
            tools.argument_files.insert(name, content);
        }
    }
    if tools.failing.contains(&tool.as_str()) {
        return Ok(output(1, "tool output\n", "tool error\n"));
    }
    let first = args.first().map_or("", String::as_str);
    match tool.as_str() {
        "java" => return Ok(output(0, "openjdk version \"17.0.2\" 2022-01-18\n", "")),
        "java_home" => return Ok(output(0, "/work/jdk\n", "")),
        "aapt2" if first == "compile" => write(host, after(&args, "-o"), b"compiled")?,
        "aapt2" => {
            write(host, after(&args, "-o"), b"apk")?;
            let generated = after(&args, "--java");
            if !generated.is_empty() {
                write(host, &format!("{generated}/com/example/R.java"), b"class R")?;
            }
        }
        "javac" => {
            write(host, &format!("{}/App.class", after(&args, "-d")), b"class")?;
        }
        "jar" if first == "cfM" => {
            write(host, args.get(1).map_or("", String::as_str), b"jar")?;
        }
        "jar" => {
            let mut found = BTreeMap::new();
            tree(
                host,
                &to_native(after(&args, "-C").as_bytes()),
                "",
                &mut found,
            )?;
            tools.entries.insert(first.to_owned(), found);
        }
        "d8" => write(
            host,
            &format!("{}/classes.dex", after(&args, "--output")),
            b"dex",
        )?,
        "zipalign" => {
            let input = args.iter().rev().nth(1).map_or("", String::as_str);
            let content = load(host, input)?;
            write(host, args.last().map_or("", String::as_str), &content)?;
        }
        "keytool" => write(host, after(&args, "-keystore"), b"keystore")?,
        "apksigner" if first == "sign" => {
            write(host, after(&args, "--out"), b"signed")?;
        }
        "llvm-strip" => write(host, after(&args, "-o"), b"stripped --strip-unneeded\n")?,
        "llvm-readelf" => {
            let content = load(host, args.last().map_or("", String::as_str))?;
            let needed: String = content
                .lines()
                .filter_map(|line| line.strip_prefix(b"needed "))
                .map(|library| format!(" 0x1 (NEEDED) Shared library: [{}]\n", library.as_bstr()))
                .collect();
            return Ok(output(0, &needed, ""));
        }
        "curl" => {
            let Input::Bytes(config) = &request.stdin else {
                return Ok(output(2, "", "no config"));
            };
            // Only the repository `https://repo.test/ok` has files.
            if !config.contains_str("repo.test/ok/g/a/1/a-1.pom") {
                return Ok(output(22, "", "404"));
            }
            write(
                host,
                after(&args, "--output"),
                b"<project><packaging>pom</packaging></project>",
            )?;
        }
        _ => {}
    }
    Ok(success())
}

const ELF_NEEDED: &[u8] = b"\x7fELF debug\nneeded libc++_shared.so\n";
const ELF: &[u8] = b"\x7fELF debug\n";
const NOT_ELF: &[u8] = b"not a real library\n";

/// The files of the upstream `APKTestApp` project, on a host build.
fn sample_project() -> (Fixture, String) {
    let fixture = Fixture::new();
    fixture.file("payload/lib/libapp.so", "host library");
    fixture.file(
        "payload/res/values/strings.xml",
        "<resources>app</resources>",
    );
    fixture.file("payload/assets/app.txt", "app asset");
    fixture.file(
        "res-overlay/values/strings.xml",
        "<resources>overlay</resources>",
    );
    fixture.file("java/com/example/App.java", "class App {}");
    let aar_manifest = b"<manifest package=\"com.example.lib\">\n  <uses-permission android:name=\"android.permission.INTERNET\"/>\n</manifest>\n";
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("AndroidManifest.xml", aar_manifest),
        ("res/values/strings.xml", b"<resources>lib</resources>"),
        ("assets/lib.txt", b"testlib asset\n"),
        ("jni/x86_64/libstripped.so", ELF_NEEDED),
        ("jni/x86_64/libkept.so", ELF),
    ];
    for abi in [
        "jni/arm64-v8a/libaar.so",
        "jni/armeabi-v7a/libaar.so",
        "jni/x86/libaar.so",
        "jni/x86_64/libaar.so",
    ] {
        entries.push((abi, NOT_ELF));
    }
    fixture.zip("payload/testlib.aar", &entries);
    fixture.zip(
        "payload/testlib2.aar",
        &[("assets/lib.txt", b"testlib2 asset\n")],
    );
    for triple in ["aarch64-linux-android", "x86_64-linux-android"] {
        fixture.file(
            &format!("ndk/toolchains/llvm/prebuilt/host/sysroot/usr/lib/{triple}/libc++_shared.so"),
            "\u{7f}ELF libc++\n",
        );
    }
    for tool in ["llvm-strip", "llvm-readelf"] {
        fixture.file(&format!("bin/{tool}"), "");
    }
    let config = format!(
        "set(CPACK_APK_PACKAGE com.example.app)
set(CPACK_APK_JAVA_SOURCE_DIRECTORIES \"{java}\")
set(CPACK_APK_MANIFEST_PLACEHOLDERS \"flavor=test-flavor\")
set(CPACK_APK_VERSION_CODE 42)
set(CPACK_APK_STRIP_EXECUTABLE \"{strip}\")
set(CPACK_READELF_EXECUTABLE \"{readelf}\")
set(CPACK_APK_KEEP_DEBUG_SYMBOLS \"libke?t*.so\")
set(CPACK_APK_NDK_ROOT \"{ndk}\")
",
        java = fixture.at("java"),
        strip = fixture.at("bin/llvm-strip"),
        readelf = fixture.at("bin/llvm-readelf"),
        ndk = fixture.at("ndk"),
    );
    (fixture, config)
}

/// `APKTestApp`: explicit resource directories and a target API level.
#[test]
fn upstream_test_app_runs_the_build_tool_pipeline() {
    let (fixture, mut config) = sample_project();
    config.push_str(&format!(
        "set(CPACK_APK_TARGET_SDK_VERSION 35)\nset(CPACK_APK_RESOURCE_DIRECTORIES \"{};res-overlay\")\n",
        fixture.at("payload/res")
    ));
    let outcome = fixture.run(&config);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.stderr, "");
    let keystore = fixture.at("home/.android/debug.keystore");
    for expected in [
        "CPack: Create package using APK\n".to_owned(),
        format!("-- CPack APK: Generating a debug keystore at '{keystore}'.\n"),
        format!(
            "CPack: - package: {} generated.\n",
            fixture.at("Sample.apk")
        ),
    ] {
        assert!(outcome.stdout.contains(&expected), "{}", outcome.stdout);
    }
    assert_eq!(
        read(fixture.host.as_ref(), &fixture.path("Sample.apk")),
        b"signed"
    );

    let tools: Vec<String> = fixture
        .calls()
        .iter()
        .map(|call| {
            let first = call.args.first().map_or("", String::as_str);
            let mode = ["compile", "link", "sign", "verify", "cfM", "ufM", "u0fM"]
                .into_iter()
                .find(|mode| *mode == first);
            mode.map_or_else(|| call.tool.clone(), |mode| format!("{} {mode}", call.tool))
        })
        .filter(|tool| !tool.starts_with("llvm-"))
        .collect();
    assert_eq!(
        tools,
        [
            "java",
            "aapt2 compile",
            "aapt2 compile",
            "aapt2 compile",
            "aapt2 link",
            "javac",
            "jar cfM",
            "d8",
            "jar ufM",
            "jar u0fM",
            "zipalign",
            "keytool",
            "apksigner sign",
            "apksigner verify",
        ]
    );

    // The resources of the archive come first, then the explicit directories.
    let compiled: Vec<String> = fixture
        .calls_of("aapt2")
        .iter()
        .filter(|call| call.args.first().is_some_and(|arg| arg == "compile"))
        .map(|call| after(&call.args, "--dir").to_owned())
        .collect();
    assert_eq!(
        compiled,
        [
            fixture.work("aar/0-testlib/res"),
            fixture.at("payload/res"),
            fixture.at("res-overlay"),
        ]
    );
    let sdk = fixture.at("sdk");
    let link = fixture.args_of("aapt2", 3);
    let expected: Vec<String> = [
        "link",
        "-o",
        &fixture.work("unaligned.apk"),
        "-I",
        &format!("{sdk}/platforms/android-35/android.jar"),
        "--manifest",
        &fixture.work("AndroidManifest.xml"),
        "--auto-add-overlay",
        "-0",
        ".so",
        // The assets that override go first.
        "-A",
        &fixture.at("_CPack_Packages/APK/Sample/assets"),
        "-A",
        &fixture.work("aar/1-testlib2/assets"),
        "-A",
        &fixture.work("aar/0-testlib/assets"),
        "--version-name",
        "1.2.3",
        "--java",
        &fixture.work("gen"),
        "--extra-packages",
        "com.example.lib",
        "--target-sdk-version",
        "35",
        &fixture.work("resources-0.zip"),
        "-R",
        &fixture.work("resources-1.zip"),
        "-R",
        &fixture.work("resources-2.zip"),
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(link, expected);

    let javac = fixture.args_of("javac", 0);
    assert_eq!(
        javac,
        [
            "-d".to_owned(),
            fixture.work("classes"),
            format!("@{}", fixture.work("javac-arguments.txt")),
        ]
    );
    assert_eq!(
        fixture.argument_file("javac-arguments.txt"),
        format!(
            "-classpath \"{sdk}/platforms/android-35/android.jar\"\n-source 11\n-target 11\n\"{}\"\n\"{}\"\n",
            fixture.at("java/com/example/App.java"),
            fixture.work("gen/com/example/R.java"),
        )
    );
    assert_eq!(
        fixture.args_of("d8", 0),
        [
            "--lib".to_owned(),
            format!("{sdk}/platforms/android-35/android.jar"),
            "--output".to_owned(),
            fixture.work("dex"),
            "--min-api".to_owned(),
            "24".to_owned(),
            "--release".to_owned(),
            format!("@{}", fixture.work("d8-arguments.txt")),
        ]
    );
    assert_eq!(
        fixture.argument_file("d8-arguments.txt"),
        format!("{}\n", fixture.work("classes.jar"))
    );

    // Libraries of the archive for all ABIs, because this is a host build.
    assert_eq!(
        fixture.entry_names("u0fM"),
        [
            "lib/arm64-v8a/libaar.so",
            "lib/armeabi-v7a/libaar.so",
            "lib/libapp.so",
            "lib/x86/libaar.so",
            "lib/x86_64/libaar.so",
            "lib/x86_64/libc++_shared.so",
            "lib/x86_64/libkept.so",
            "lib/x86_64/libstripped.so",
        ]
    );
    for (library, content) in [
        ("libstripped.so", "stripped --strip-unneeded\n"),
        ("libkept.so", "\u{7f}ELF debug\n"),
        ("libaar.so", "not a real library\n"),
        ("libc++_shared.so", "stripped --strip-unneeded\n"),
    ] {
        assert_eq!(
            fixture.entry("u0fM", &format!("lib/x86_64/{library}")),
            Some(content.to_owned()),
            "{library}"
        );
    }
    // The manifest, `res/`, `assets/`, and the archives are not copied.
    assert_eq!(fixture.entry_names("ufM"), ["classes.dex"]);

    assert_eq!(
        fixture.args_of("zipalign", 0),
        [
            "-P".to_owned(),
            "16".to_owned(),
            "-f".to_owned(),
            "4".to_owned(),
            fixture.work("unaligned.apk"),
            fixture.work("aligned.apk"),
        ]
    );
    assert_eq!(
        fixture.args_of("keytool", 0),
        [
            "-genkeypair",
            "-keystore",
            &keystore,
            "-storepass:env",
            "CPACK_APK_KEYSTORE_PASSWORD",
            "-alias",
            "androiddebugkey",
            "-keypass:env",
            "CPACK_APK_KEY_PASSWORD",
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-validity",
            "10000",
            "-dname",
            "CN=Android Debug,O=Android,C=US",
        ]
    );
    let package = fixture.at("_CPack_Packages/APK/Sample.apk");
    assert_eq!(
        fixture.args_of("apksigner", 0),
        [
            "sign",
            "--ks",
            &keystore,
            "--ks-pass",
            "env:CPACK_APK_KEYSTORE_PASSWORD",
            "--ks-key-alias",
            "androiddebugkey",
            "--key-pass",
            "env:CPACK_APK_KEY_PASSWORD",
            "--out",
            &package,
            &fixture.work("aligned.apk"),
        ]
    );
    assert_eq!(fixture.args_of("apksigner", 1), ["verify", &package]);

    // The passwords go only to `keytool` and `apksigner sign`, by environment.
    for call in fixture.calls() {
        let signs = call.tool == "keytool" || call.args.first().is_some_and(|a| a == "sign");
        assert_eq!(
            call.env
                .get("CPACK_APK_KEYSTORE_PASSWORD")
                .map(String::as_str),
            signs.then_some("android"),
            "{call:?}"
        );
        assert!(!call.args.iter().any(|arg| arg == "android"), "{call:?}");
        if [
            "aapt2",
            "javac",
            "jar",
            "d8",
            "zipalign",
            "keytool",
            "apksigner",
        ]
        .contains(&call.tool.as_str())
        {
            assert_eq!(call.cwd, fixture.at("_CPack_Packages/APK/Sample.apkbuild"));
        }
    }
    let manifest = fixture.read_work("AndroidManifest.xml");
    for expected in [
        "package=\"com.example.app\"",
        "android:versionCode=\"42\"",
        "android:targetSdkVersion=\"35\"",
        "android.permission.INTERNET",
    ] {
        assert!(manifest.contains(expected), "{manifest}");
    }
}

/// `APKDefaultDirectories`: staged `res/` and `assets/`, and the target API
/// level defaults to the compile API level.
#[test]
fn staged_directories_and_target_sdk_are_the_defaults() {
    let (fixture, config) = sample_project();
    let outcome = fixture.run(&config);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let compiled: Vec<String> = fixture
        .calls_of("aapt2")
        .iter()
        .filter(|call| call.args.first().is_some_and(|arg| arg == "compile"))
        .map(|call| after(&call.args, "--dir").to_owned())
        .collect();
    assert_eq!(
        compiled,
        [
            fixture.work("aar/0-testlib/res"),
            fixture.at("_CPack_Packages/APK/Sample/res"),
        ]
    );
    let link = fixture.args_of("aapt2", 2);
    assert_eq!(after(&link, "--target-sdk-version"), "35");
    assert!(!link.contains(&"--version-code".to_owned()), "{link:?}");
    assert!(
        !fixture
            .read_work("AndroidManifest.xml")
            .contains("targetSdkVersion")
    );
}

fn sha256(content: &[u8]) -> String {
    HashAlgo::Sha256.hex_digest(content)
}

/// The local repository of upstream `maven.cmake`. Artifacts that must not be
/// resolved are not in it, so that their use fails.
fn maven_repository(fixture: &Fixture, bad_hash: bool) {
    const GROUP: &str = "com.example.maven";
    let directory = |artifact: &str, version: &str| {
        format!("maven-repo/com/example/maven/{artifact}/{version}/{artifact}-{version}")
    };
    let pom = |artifact: &str, version: &str, body: &str| {
        let base = directory(artifact, version);
        let jar = format!("{artifact} {version}\n");
        let mut sha1 = HashAlgo::Sha1.hex_digest(jar.as_bytes());
        if bad_hash && artifact == "constrained" && version == "2.0" {
            sha1 = "0".repeat(40);
        }
        fixture.file(&format!("{base}.jar"), jar);
        fixture.file(&format!("{base}.jar.sha1"), format!("{sha1}\n"));
        fixture.file(
            &format!("{base}.pom"),
            format!(
                "<?xml version=\"1.0\"?>\n<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>{GROUP}</groupId>\n  <artifactId>{artifact}</artifactId>\n  <version>{version}</version>\n  <packaging>jar</packaging>\n{body}</project>\n"
            ),
        );
    };
    let module = |artifact: &str, version: &str, variants: String| {
        fixture.file(
            &format!("{}.module", directory(artifact, version)),
            format!("{{\"formatVersion\":\"1.1\",\"variants\":[{variants}]}}"),
        );
    };
    let dependency = |module: &str, version: &str| {
        format!(
            "{{\"group\":\"{GROUP}\",\"module\":\"{module}\",\"version\":{{\"requires\":\"{version}\"}}}}"
        )
    };
    let runtime = "\"org.gradle.category\":\"library\",\"org.gradle.usage\":\"java-runtime\"";
    let file = |name: &str, hash: &str| {
        format!("\"files\":[{{\"name\":\"{name}\",\"url\":\"{name}\",\"sha256\":\"{hash}\"}}]")
    };

    let aar = fixture.zip(
        &format!("{}.aar", directory("app-dep", "1.0")),
        &[(
            "AndroidManifest.xml",
            b"<manifest package=\"com.example.maven\">\n  <uses-permission android:name=\"com.example.maven.PERMISSION\"/>\n</manifest>\n",
        )],
    );
    let aar_files = file("app-dep-1.0.aar", &sha256(&aar));
    module(
        "app-dep",
        "1.0",
        format!(
            "{{\"attributes\":{{\"org.gradle.category\":\"library\",\"org.gradle.usage\":\"java-api\"}},\"dependencies\":[{api}],{aar_files}}},
             {{\"attributes\":{{{runtime}}},\"dependencies\":[{kmp},{pom_dep},
               {{\"group\":\"{GROUP}\",\"module\":\"bom\",\"version\":{{\"requires\":\"1.0\"}},\"attributes\":{{\"org.gradle.category\":\"platform\"}}}},
               {{\"group\":\"{GROUP}\",\"module\":\"bom-managed\"}},{evicted},{evicting},{lowered}],
              \"dependencyConstraints\":[{constrained},{unused}],{aar_files}}},
             {{\"attributes\":{{\"org.gradle.category\":\"documentation\",\"org.gradle.usage\":\"java-runtime\"}},{sources}}}",
            api = dependency("api-only", "1.0"),
            kmp = dependency("kmp", "1.0"),
            pom_dep = dependency("pom-dep", "2.0-beta01"),
            evicted = dependency("evicted", "1.0"),
            evicting = dependency("evicting", "1.0"),
            lowered = dependency("lowered", "1.0"),
            constrained = dependency("constrained", "2.0"),
            unused = dependency("unused", "1.0"),
            sources = file("app-dep-1.0-sources.jar", "00"),
        ),
    );
    module(
        "bom",
        "1.0",
        format!(
            "{{\"attributes\":{{\"org.gradle.category\":\"platform\",\"org.gradle.usage\":\"java-runtime\"}},\"dependencyConstraints\":[{}]}}",
            dependency("bom-managed", "1.0")
        ),
    );
    pom("bom-managed", "1.0", "");
    let redirect = |artifact: &str| {
        format!(
            "\"available-at\":{{\"url\":\"x\",\"group\":\"{GROUP}\",\"module\":\"{artifact}\",\"version\":\"1.0\"}}"
        )
    };
    let platform =
        |kind: &str| format!("{runtime},\"org.jetbrains.kotlin.platform.type\":\"{kind}\"");
    module(
        "kmp",
        "1.0",
        format!(
            "{{\"attributes\":{{\"org.gradle.usage\":\"kotlin-metadata\",\"org.jetbrains.kotlin.platform.type\":\"common\"}},{}}},
             {{\"attributes\":{{{}}},{}}},
             {{\"attributes\":{{{}}},{}}}",
            file("kmp-1.0.jar", "00"),
            platform("jvm"),
            redirect("kmp-jvm"),
            platform("androidJvm"),
            redirect("kmp-android"),
        ),
    );
    let jar = b"kmp-android 1.0\n";
    fixture.file(&format!("{}.jar", directory("kmp-android", "1.0")), jar);
    module(
        "kmp-android",
        "1.0",
        format!(
            "{{\"attributes\":{{\"com.android.build.api.attributes.BuildTypeAttr\":\"debug\",{android}}},{debug}}},
             {{\"attributes\":{{\"com.android.build.api.attributes.BuildTypeAttr\":\"release\",{android}}},\"dependencies\":[{pom_dep}],{release}}}",
            android = platform("androidJvm"),
            debug = file("kmp-android-1.0-debug.jar", "00"),
            pom_dep = dependency("pom-dep", "2.0"),
            release = file("kmp-android-1.0.jar", &sha256(jar)),
        ),
    );

    let item = |artifact: &str, rest: &str| {
        format!(
            "<dependency><groupId>{GROUP}</groupId><artifactId>{artifact}</artifactId>{rest}</dependency>\n"
        )
    };
    let version = |version: &str| format!("<version>{version}</version>");
    pom(
        "pom-dep",
        "2.0-beta01",
        &format!(
            "<dependencyManagement><dependencies>{}</dependencies></dependencyManagement><dependencies>{}{}{}</dependencies>",
            item("managed-only", &version("1.0")),
            item(
                "constrained",
                "<version>1.0</version><scope>compile</scope>"
            ),
            item("test-only", "<version>1.0</version><scope>test</scope>"),
            item(
                "optional-only",
                "<version>1.0</version><optional>true</optional>"
            ),
        ),
    );
    pom(
        "pom-dep",
        "2.0",
        &format!(
            "<description>Unbalanced [ bracket</description>
             <properties><constrained.version>1.0</constrained.version></properties>
             <dependencyManagement><dependencies>{}{}</dependencies></dependencyManagement>
             <dependencies>{}{}{}{}<!-- {} --></dependencies>
             <build><plugins><plugin><dependencies>{}</dependencies></plugin></plugins></build>
             <profiles><profile><dependencies>{}</dependencies></profile></profiles>",
            item("test-only", "<version>[1.0,)</version><scope>test</scope>"),
            item("pom-managed", &version("1.0")),
            item("test-only", "<version>[1.0,)</version><scope>test</scope>"),
            item("constrained", &version("${constrained.version}")),
            item("pom-managed", ""),
            item(
                "excluding",
                &format!(
                    "<version>[1.0]</version><exclusions><exclusion><groupId>{GROUP}</groupId><artifactId>excluded</artifactId></exclusion></exclusions>"
                )
            ),
            item("commented-out", &version("1.0")),
            item("plugin-only", &version("1.0")),
            item("profile-only", &version("1.0")),
        ),
    );
    pom("pom-managed", "1.0", "");
    pom(
        "excluding",
        "1.0",
        &format!(
            "<dependencies>{}</dependencies>",
            item("excluded", &version("1.0"))
        ),
    );
    pom("constrained", "1.0", "");
    pom("constrained", "2.0", "");
    pom(
        "evicted",
        "1.0",
        &format!(
            "<dependencies>{}</dependencies>",
            item("lowered", &version("2.0"))
        ),
    );
    pom("evicted", "1.1", "");
    pom(
        "evicting",
        "1.0",
        "<dependencies><dependency><groupId>${project.groupId}</groupId><artifactId>evicted</artifactId><version>1.1</version></dependency></dependencies>",
    );
    pom("lowered", "1.0", "");
    pom("lowered", "2.0", "");
}

const MAVEN_CONFIG: &str = "set(CPACK_APK_MAVEN_DEPENDENCIES com.example.maven:app-dep:1.0)
set(CPACK_APK_MAVEN_REPOSITORIES missing-repo maven-repo)
";

/// `APKMaven`: only the archives of the selected versions and variants.
#[test]
fn upstream_maven_graph_selects_the_same_archives() {
    let fixture = Fixture::new();
    maven_repository(&fixture, false);
    let outcome = fixture.run(MAVEN_CONFIG);
    assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    assert!(
        outcome.stdout.contains(
            "CPack: Create package\n-- CPack APK: Resolving Maven dependencies: com.example.maven:app-dep:1.0\n-- CPack APK: Downloaded file://"
        ),
        "{}",
        outcome.stdout
    );
    let mut found = BTreeMap::new();
    let cache = fixture.path("_CPack_Packages/maven");
    assert!(tree(&fixture.host, &cache, "", &mut found).is_ok());
    let archives: Vec<&str> = found
        .keys()
        .filter(|name| name.ends_with(".aar") || name.ends_with(".jar"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        archives,
        [
            "com/example/maven/app-dep/1.0/app-dep-1.0.aar",
            "com/example/maven/bom-managed/1.0/bom-managed-1.0.jar",
            "com/example/maven/constrained/2.0/constrained-2.0.jar",
            "com/example/maven/evicted/1.1/evicted-1.1.jar",
            "com/example/maven/evicting/1.0/evicting-1.0.jar",
            "com/example/maven/excluding/1.0/excluding-1.0.jar",
            "com/example/maven/kmp-android/1.0/kmp-android-1.0.jar",
            "com/example/maven/lowered/1.0/lowered-1.0.jar",
            "com/example/maven/pom-dep/2.0/pom-dep-2.0.jar",
            "com/example/maven/pom-managed/1.0/pom-managed-1.0.jar",
        ]
    );
    assert!(
        fixture
            .read_work("AndroidManifest.xml")
            .contains("\"com.example.maven.PERMISSION\"")
    );
    // The jars go to `d8`; the archive has no code.
    let jars = fixture.argument_file("d8-arguments.txt");
    assert_eq!(jars.lines().count(), 9, "{jars}");

    // A later run takes the cached files and downloads nothing.
    fixture.remove("maven-repo");
    let again = fixture.run(MAVEN_CONFIG);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert!(!again.stdout.contains("Downloaded"), "{}", again.stdout);
}

/// `APKMavenBadHash`.
#[test]
fn upstream_maven_bad_hash_reports_the_module_diagnostic() {
    let fixture = Fixture::new();
    maven_repository(&fixture, true);
    let outcome = fixture.run(MAVEN_CONFIG);
    assert_eq!(outcome.code, 1);
    let url = format!(
        "file://{}/com/example/maven/constrained/2.0/constrained-2.0.jar",
        fixture.at("maven-repo")
    );
    let actual = HashAlgo::Sha1.hex_digest(b"constrained 2.0\n");
    let head = "CMake Error at ";
    assert!(outcome.stderr.starts_with(head), "{}", outcome.stderr);
    let expected = format!(
        "/Modules/Internal/CPack/CPackAPKMaven.cmake:66 (message):
  CPack APK: The file downloaded from

    {url}

  does not have the SHA1 hash the repository publishes.

    Expected: 0000000000000000000000000000000000000000
    Actual:   {actual}


CPack Error: Error while executing CPackAPK.cmake
CPack Error: Problem compressing the directory
CPack Error: Error when generating package: sample
"
    );
    assert!(outcome.stderr.ends_with(&expected), "{}", outcome.stderr);
    let part = fixture
        .path("_CPack_Packages/maven/com/example/maven/constrained/2.0/constrained-2.0.jar.part");
    assert!(fixture.host.metadata(&part, Follow::No).is_err());
}

#[test]
fn maven_downloads_remote_files_with_file_download() {
    let fixture = Fixture::new();
    let outcome = fixture.run(
        "set(CPACK_APK_MAVEN_DEPENDENCIES g:a:1)
set(CPACK_APK_MAVEN_REPOSITORIES https://repo.test/none/ https://repo.test/ok)",
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome
            .stdout
            .contains("-- CPack APK: Downloaded https://repo.test/ok/g/a/1/a-1.pom\n"),
        "{}",
        outcome.stdout
    );
    // Module metadata first, from each repository, then the POM.
    assert_eq!(fixture.calls_of("curl").len(), 4);
}

#[test]
fn maven_errors_match_the_module_messages() {
    let project = |body: &str| format!("<project>{body}</project>");
    let dependency = |version: &str| {
        project(&format!(
            "<dependencies><dependency><groupId>g</groupId><artifactId>b</artifactId>{version}</dependency></dependencies>"
        ))
    };
    let cases = [
        ("g:a", String::new(), 105, "'g:a' is not of the form"),
        (
            "g:a:1",
            dependency("<version>[1.0,)</version>"),
            121,
            "requires the version range",
        ),
        ("g:a:1", dependency(""), 651, "does not give the version of"),
        (
            "g:a:1",
            dependency("<version>${nope}</version>"),
            526,
            "refers to the unknown",
        ),
        (
            "g:a:1",
            dependency("<version>${v}</version><x/>")
                .replace("<project>", "<project><properties><v>${v}</v></properties>"),
            526,
            "refer to each other",
        ),
        ("g:missing:1", String::new(), 707, "was not found in any of"),
        (
            "g:a:1",
            dependency("<version>1</version>").replace(
                "<artifactId>b</artifactId>",
                "<artifactId>../b</artifactId>",
            ),
            84,
            "Unsafe Maven repository path",
        ),
    ];
    for (root, pom, line, message) in cases {
        let fixture = Fixture::new();
        fixture.file("repo/g/a/1/a-1.pom", pom);
        let outcome = fixture.run(&format!(
            "set(CPACK_APK_MAVEN_DEPENDENCIES {root})\nset(CPACK_APK_MAVEN_REPOSITORIES repo)"
        ));
        assert_eq!(outcome.code, 1, "{message}");
        let at = format!("CPackAPKMaven.cmake:{line} (message):");
        let flat = outcome
            .stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            flat.contains(&at) && flat.contains(message),
            "{}",
            outcome.stderr
        );
    }
}

#[test]
fn maven_module_errors_and_missing_versions() {
    let cases = [
        (
            r#"{"variants":[]}"#,
            350,
            "has no variant for the Java runtime",
        ),
        (
            r#"{"variants":[{"attributes":{"org.gradle.usage":"java-runtime"},"dependencies":[{"group":"g","module":"b"}]}]}"#,
            950,
            "g:b are required without a version",
        ),
        (
            r#"{"variants":[{"attributes":{"org.gradle.usage":"java-runtime"},"files":[{"url":"gone.jar","sha256":"00"}]}]}"#,
            966,
            "'gone.jar' of the Maven artifact 'g:a:1' could not be downloaded.",
        ),
        ("{", 281, "Invalid module metadata"),
    ];
    for (module, line, message) in cases {
        let fixture = Fixture::new();
        fixture.file("repo/g/a/1/a-1.module", module);
        let outcome = fixture
            .run("set(CPACK_APK_MAVEN_DEPENDENCIES g:a:1)\nset(CPACK_APK_MAVEN_REPOSITORIES repo)");
        assert_eq!(outcome.code, 1, "{message}");
        let at = format!("CPackAPKMaven.cmake:{line} (message):");
        let flat = outcome
            .stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            flat.contains(&at) && flat.contains(message),
            "{}",
            outcome.stderr
        );
    }
}

/// `APKSuperBuild`: two build trees, one ABI each, in one APK.
#[test]
fn superbuild_packages_each_abi_and_ignores_components() {
    let fixture = Fixture::new();
    let mut projects = Vec::new();
    for abi in ["arm64-v8a", "x86_64"] {
        fixture.file(
            &format!("{abi}/cmake_install.cmake"),
            format!(
                "if(CMAKE_INSTALL_COMPONENT)\n  message(FATAL_ERROR component)\nendif()\nfile(WRITE \"${{CMAKE_INSTALL_PREFIX}}/lib/{abi}/libapp.so\" app)\nfile(WRITE \"${{CMAKE_INSTALL_PREFIX}}/AndroidManifest.xml\" [[{MANIFEST}]])\n"
            ),
        );
        projects.push(format!("{};App;ALL;/", fixture.at(abi)));
    }
    let mut entries: Vec<(&str, &[u8])> = Vec::new();
    for entry in [
        "jni/arm64-v8a/libaar.so",
        "jni/armeabi-v7a/libaar.so",
        "jni/x86/libaar.so",
        "jni/x86_64/libaar.so",
    ] {
        entries.push((entry, NOT_ELF));
    }
    fixture.zip("lib.aar", &entries);
    let outcome = fixture.run_staged(&format!(
        "set(CPACK_INSTALL_CMAKE_PROJECTS \"{}\")
set(CPACK_CMAKE_GENERATOR Ninja)
set(CPACK_APK_JARS lib.aar)
set(CPACK_COMPONENTS_ALL \"a;b\")
set(CPACK_ARCHIVE_COMPONENT_INSTALL ON)",
        projects.join(";")
    ));
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        fixture.entry_names("u0fM"),
        [
            "lib/arm64-v8a/libaar.so",
            "lib/arm64-v8a/libapp.so",
            "lib/x86_64/libaar.so",
            "lib/x86_64/libapp.so",
        ]
    );
    // No sources and no archive code: no `javac` and no `d8`.
    assert!(fixture.calls_of("javac").is_empty());
    assert!(fixture.calls_of("d8").is_empty());
}

#[test]
fn absolute_install_destinations_are_errors() {
    let fixture = Fixture::new();
    fixture.file(
        "build/cmake_install.cmake",
        "if(NOT CMAKE_ERROR_ON_ABSOLUTE_INSTALL_DESTINATION)\n  return()\nendif()\nmessage(FATAL_ERROR \"absolute destination rejected\")\n",
    );
    let outcome = fixture.run_staged(&format!(
        "set(CPACK_INSTALL_CMAKE_PROJECTS \"{};App;ALL;/\")\nset(CPACK_CMAKE_GENERATOR Ninja)",
        fixture.at("build")
    ));
    assert_eq!(outcome.code, 1);
    assert!(
        outcome.stderr.contains("absolute destination rejected"),
        "{}",
        outcome.stderr
    );
}

/// `CPACK_APK_ABI` moves `lib/*.so` into the ABI directory.
#[test]
fn abi_and_compression_settings_lay_out_the_entries() {
    let fixture = Fixture::new();
    fixture.file("payload/lib/libapp.so", "app");
    fixture.file("payload/lib/x86/libother.so", "other");
    fixture.file("payload/data/a.bin", "bin");
    fixture.file("payload/assets/raw.jar", "an asset, not code");
    fixture.file("payload/extra.jar", "code");
    let outcome = fixture.run(
        "set(CPACK_APK_ABI arm64-v8a)\nset(CPACK_APK_NO_COMPRESS_EXTENSIONS .bin)\nset(CPACK_APK_D8_EXTRA_OPTIONS --debug)",
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(fixture.entry_names("u0fM"), ["data/a.bin"]);
    assert_eq!(
        fixture.entry_names("ufM"),
        [
            "classes.dex",
            "lib/arm64-v8a/libapp.so",
            "lib/x86/libother.so",
        ]
    );
    let d8 = fixture.args_of("d8", 0);
    assert!(!d8.contains(&"--release".to_owned()), "{d8:?}");
    assert!(d8.contains(&"--debug".to_owned()), "{d8:?}");
    assert_eq!(
        fixture.argument_file("d8-arguments.txt"),
        format!("{}\n", fixture.at("_CPack_Packages/APK/Sample/extra.jar"))
    );
}

#[test]
fn signing_settings_choose_the_key() {
    let fixture = Fixture::new();
    fixture.file("my.keystore", "key");
    let outcome = fixture.run(
        "set(CPACK_APK_KEYSTORE my.keystore)
set(CPACK_APK_KEYSTORE_PASSWORD secret)
set(CPACK_APK_KEY_ALIAS release)
set(CPACK_APK_APKSIGNER_EXTRA_OPTIONS --v4-signing-enabled false)
set(CPACK_APK_ZIPALIGN_OPTIONS -f 4)
set(CPACK_APK_DEBUG ON)",
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(fixture.calls_of("keytool").is_empty());
    let sign = fixture.calls_of("apksigner").into_iter().next();
    let sign = sign.map(|call| (call.args, call.env)).unwrap_or_default();
    assert_eq!(after(&sign.0, "--ks"), fixture.at("my.keystore"));
    assert_eq!(after(&sign.0, "--ks-key-alias"), "release");
    assert_eq!(after(&sign.0, "--v4-signing-enabled"), "false");
    // The key password defaults to the keystore password.
    for name in ["CPACK_APK_KEYSTORE_PASSWORD", "CPACK_APK_KEY_PASSWORD"] {
        assert_eq!(sign.1.get(name).map(String::as_str), Some("secret"));
    }
    assert!(!outcome.stderr.contains("secret"), "{}", outcome.stderr);
    for line in [
        "CPackAPK:Debug: Android SDK: ",
        "CPackAPK:Debug: Running aapt2 link: ",
        "CPackAPK:Debug: Running zipalign: ",
    ] {
        assert!(outcome.stderr.contains(line), "{}", outcome.stderr);
    }
    assert_eq!(
        fixture.args_of("zipalign", 0).first(),
        Some(&"-f".to_owned())
    );
}

#[test]
fn unsigned_packages_warn_and_old_build_tools_align_to_four_kilobytes() {
    let fixture = Fixture::new();
    for tool in ["aapt2", "d8", "zipalign", "apksigner"] {
        fixture.file(&format!("sdk/build-tools/34.0.0/{tool}"), "");
    }
    fixture.remove("sdk/build-tools/35.0.0");
    let outcome = fixture.run("set(CPACK_APK_SIGN OFF)");
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(fixture.calls_of("apksigner").is_empty());
    assert_eq!(
        fixture.args_of("zipalign", 0).get(..3),
        Some(&["-p".to_owned(), "-f".to_owned(), "4".to_owned()][..])
    );
    assert!(
        outcome
            .stderr
            .contains("CPackAPK.cmake:1712 (message):\n  CPack APK: '")
            && outcome.stderr.contains("is not signed"),
        "{}",
        outcome.stderr
    );
    assert_eq!(
        read(fixture.host.as_ref(), &fixture.path("Sample.apk")),
        b"apk"
    );
}

/// The SDK next to the NDK, the newest versions, and the JDK of `javac` on `PATH`.
#[test]
fn discovery_follows_the_environment() {
    let fixture = Fixture::new();
    for tool in ["aapt2", "d8", "zipalign", "apksigner"] {
        fixture.file(&format!("sdk/build-tools/9.0.0/{tool}"), "");
    }
    fixture.file("sdk/platforms/android-9/android.jar", "old");
    fixture.dir("sdk/platforms/android-35-ext");
    fixture.dir("sdk/ndk/27.0.1/toolchains");
    fixture.file(
        "sdk/ndk/27.0.1/toolchains/llvm/prebuilt/host/bin/llvm-strip",
        "",
    );
    fixture.file(
        "sdk/ndk/9.0/toolchains/llvm/prebuilt/host/bin/llvm-strip",
        "",
    );
    fixture.file("payload/lib/x86/libapp.so", ELF);
    fixture.unset_env("JAVA_HOME");
    fixture.env("PATH", "jdk/bin");
    fixture.env("ANDROID_NDK_HOME", "sdk/ndk/27.0.1");
    fixture.env("ANDROID_USER_HOME", "user");
    let outcome = fixture.run("unset(CPACK_APK_SDK_ROOT)");
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let link = fixture.args_of("aapt2", 0);
    assert_eq!(
        after(&link, "-I"),
        fixture.at("sdk/platforms/android-35/android.jar")
    );
    // 35.0.0 is newer than 9.0.0 in natural order.
    assert_eq!(after(&fixture.args_of("zipalign", 0), "-P"), "16");
    assert_eq!(fixture.calls_of("llvm-strip").len(), 1);
    // The Java tools get the JDK that `javac` on the `PATH` belongs to.
    for call in fixture.calls_of("jar") {
        assert_eq!(call.env.get("JAVA_HOME"), Some(&fixture.at("jdk")));
    }
    assert!(
        outcome.stdout.contains(&fixture.at("user/debug.keystore")),
        "{}",
        outcome.stdout
    );
    // No `llvm-readelf`, so the library cannot be checked.
    assert!(
        outcome.stderr.contains("CPackAPK.cmake:1648 (message):"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn macos_asks_java_home_for_the_jdk() {
    let fixture = Fixture::new();
    let _ = fixture
        .host
        .seed_file(Path::new("/usr/libexec/java_home"), b"");
    let system = fixture.host.system();
    assert!(
        fixture
            .host
            .set_system(SystemInfo {
                sysname: "Darwin".into(),
                ..system
            })
            .is_ok()
    );
    fixture.unset_env("JAVA_HOME");
    let outcome = fixture.run("");
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(fixture.calls_of("java_home").len(), 1);
}

#[test]
fn native_library_warnings_do_not_stop_the_package() {
    let fixture = Fixture::new();
    fixture.file("payload/lib/mips/libneeds.so", ELF_NEEDED);
    fixture.file("payload/lib/x86/libplain.so", ELF);
    let outcome = fixture.run("");
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let flat = outcome
        .stderr
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for expected in [
        "CPackAPK.cmake:1648 (message): CPack APK: No readelf found",
        "CPackAPK.cmake:1661 (message): CPack APK: No llvm-strip found in the Android NDK",
    ] {
        assert!(flat.contains(expected), "{}", outcome.stderr);
    }

    for tool in ["llvm-strip", "llvm-readelf"] {
        fixture.file(&format!("bin/{tool}"), "");
    }
    let tools = format!(
        "set(CPACK_APK_STRIP_EXECUTABLE \"{}\")\nset(CPACK_READELF_EXECUTABLE \"{}\")",
        fixture.at("bin/llvm-strip"),
        fixture.at("bin/llvm-readelf")
    );
    let outcome = fixture.run(&tools);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let flat = outcome
        .stderr
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        flat.contains(
            "CPackAPK.cmake:1640 (message): CPack APK: Native libraries for mips are linked to libc++_shared.so"
        ),
        "{}",
        outcome.stderr
    );

    lock(&fixture.tools).failing = vec!["llvm-strip", "llvm-readelf"];
    let outcome = fixture.run(&tools);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let flat = outcome
        .stderr
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for expected in [
        "CPackAPK.cmake:1501 (message): CPack APK: Unable to read the dynamic section of",
        "CPackAPK.cmake:1525 (message): CPack APK: Unable to strip",
    ] {
        assert!(flat.contains(expected), "{}", outcome.stderr);
    }
}

/// `javac` compiles against a system image of the Android platform.
#[test]
fn java_system_image_comes_from_the_platform() {
    let fixture = Fixture::new();
    fixture.zip(
        "sdk/platforms/android-35/core-for-system-modules.jar",
        &[
            ("java/lang/Object.class", b"c"),
            ("java/util/List.class", b"c"),
            ("META-INF/MANIFEST.MF", b"m"),
        ],
    );
    fixture.file("jdk/lib/jrt-fs.jar", "fs");
    fixture.file("src/A.java", "class A {}");
    let config = "set(CPACK_APK_JAVA_SOURCE_DIRECTORIES src)";
    let outcome = fixture.run(config);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        fixture.read_work("java-system/module-info.java"),
        "module java.base {\n  exports java.lang;\n  exports java.util;\n}\n"
    );
    let jmod = fixture.args_of("jmod", 0);
    assert_eq!(after(&jmod, "--module-version"), "17");
    assert_eq!(fixture.calls_of("jlink").len(), 1);
    assert_eq!(fixture.read_work("java-system/image/lib/jrt-fs.jar"), "fs");
    assert!(
        fixture
            .argument_file("javac-arguments.txt")
            .contains(&format!(
                "--system \"{}\"\n",
                fixture.work("java-system/image")
            ))
    );

    // Before Java 9, `android.jar` is the boot class path instead.
    let outcome = fixture.run(&format!("{config}\nset(CPACK_APK_JAVA_VERSION 1.8)"));
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        fixture
            .argument_file("javac-arguments.txt")
            .contains("-source 1.8\n-target 1.8\n-bootclasspath \"")
    );

    // `--release` stops the default release and the system image.
    let outcome = fixture.run(&format!(
        "{config}\nset(CPACK_APK_JAVAC_EXTRA_OPTIONS --release 17)"
    ));
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let arguments = fixture.argument_file("javac-arguments.txt");
    assert!(!arguments.contains("-source"), "{arguments}");
    assert!(!arguments.contains("--system"), "{arguments}");
}

/// The line of each fatal message of `CPackAPK.cmake`, and what causes it.
#[test]
fn every_configuration_error_matches_the_module_message() {
    type Setup = fn(&Fixture);
    let none: Setup = |_| {};
    let cases: &[(u32, &str, &str, Setup)] = &[
        (
            110,
            "set(CPACK_APK_SDK_ROOT nowhere)",
            "CPACK_APK_SDK_ROOT is set to 'nowhere', which holds no 'build-tools' directory.",
            none,
        ),
        (
            115,
            "unset(CPACK_APK_SDK_ROOT)",
            "Cannot find the Android SDK.",
            none,
        ),
        (127, "", "No build tools found in", |f| {
            f.remove("sdk/build-tools/35.0.0");
            f.dir("sdk/build-tools/preview");
        }),
        (
            136,
            "set(CPACK_APK_BUILD_TOOLS_VERSION 1.0)",
            "Android SDK build tools version '1.0' not found at",
            none,
        ),
        (148, "", "No platform found in", |f| {
            f.remove("sdk/platforms");
        }),
        (
            157,
            "set(CPACK_APK_COMPILE_SDK_VERSION 12)",
            "Install the 'platforms;android-12' SDK package",
            none,
        ),
        (183, "", "'zipalign' not found in", |f| {
            f.remove("sdk/build-tools/35.0.0/zipalign");
        }),
        (
            217,
            "set(CPACK_APK_STRIP_EXECUTABLE no-strip)",
            "CPACK_APK_STRIP_EXECUTABLE is set to 'no-strip', which does not exist.",
            none,
        ),
        (321, "", "No Java runtime found.", |f| {
            f.remove("jdk/bin/java");
        }),
        (344, "", "'keytool' not found in", |f| {
            f.remove("jdk/bin/keytool");
        }),
        (418, "", "No AndroidManifest.xml.", |f| {
            f.remove("payload/AndroidManifest.xml");
        }),
        (
            423,
            "set(CPACK_APK_MANIFEST gone.xml)",
            "gone.xml', which does not exist.",
            none,
        ),
        (
            478,
            "set(CPACK_APK_JARS gone.jar)",
            "listed in CPACK_APK_JARS does not exist.",
            none,
        ),
        (
            519,
            "set(CPACK_APK_JAVA_SOURCE_DIRECTORIES gone)",
            "listed in CPACK_APK_JAVA_SOURCE_DIRECTORIES is not a directory.",
            none,
        ),
        (1020, "", "has no 'package' attribute.", |f| {
            f.file("payload/AndroidManifest.xml", "<manifest/>");
        }),
        (
            1161,
            "set(CPACK_APK_RESOURCE_DIRECTORIES gone)",
            "listed in CPACK_APK_RESOURCE_DIRECTORIES is not a directory.",
            none,
        ),
        (
            1188,
            "set(CPACK_APK_ASSET_DIRECTORIES gone)",
            "listed in CPACK_APK_ASSET_DIRECTORIES is not a directory.",
            none,
        ),
        (
            1330,
            "set(CPACK_APK_JAVA_SOURCE_DIRECTORIES src)",
            "'javac' not found, but there are Java sources to compile.",
            |f| {
                f.file("src/A.java", "class A {}");
                f.remove("jdk/bin/javac");
            },
        ),
        (
            1749,
            "",
            "Cannot determine the home directory to hold the default debug keystore.",
            |f| f.unset_env("HOME"),
        ),
        (
            1777,
            "set(CPACK_APK_KEYSTORE gone.keystore)",
            "CPACK_APK_KEYSTORE is set to",
            none,
        ),
        (
            1783,
            "set(CPACK_APK_KEYSTORE my.keystore)",
            "CPACK_APK_KEY_ALIAS must name the key to sign with inside",
            |f| f.file("my.keystore", "key"),
        ),
    ];
    for (line, config, message, setup) in cases {
        let fixture = Fixture::new();
        setup(&fixture);
        let outcome = fixture.run(config);
        assert_eq!(outcome.code, 1, "{message}\n{}", outcome.stdout);
        let flat = outcome
            .stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
        // A relative path that does not exist gets the warning of `file(REAL_PATH)`.
        let missing = config.contains(" gone");
        assert_eq!(
            flat.starts_with("CMake Warning (author) at "),
            missing,
            "{}",
            outcome.stderr
        );
        assert!(
            flat.contains("CMake Error at ")
                && flat.contains(&format!("CPackAPK.cmake:{line} (message): CPack APK: "))
                && flat.contains(&message),
            "{line}\n{}",
            outcome.stderr
        );
        assert!(
            outcome.stderr.ends_with(
                "CPack Error: Error while executing CPackAPK.cmake\nCPack Error: Problem compressing the directory\nCPack Error: Error when generating package: sample\n"
            ),
            "{}",
            outcome.stderr
        );
        assert!(
            fixture
                .host
                .metadata(&fixture.path("Sample.apk"), Follow::No)
                .is_err()
        );
    }
}

#[test]
fn a_failing_tool_reports_its_command_and_output() {
    for (tool, description) in [
        ("aapt2", "aapt2 link"),
        ("zipalign", "zipalign"),
        ("apksigner", "apksigner"),
    ] {
        let fixture = Fixture::new();
        lock(&fixture.tools).failing = vec![tool];
        let outcome = fixture.run("");
        assert_eq!(outcome.code, 1, "{tool}");
        let flat = outcome
            .stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for expected in [
            format!(
                "CPackAPK.cmake:32 (message): CPack APK: {description} failed with exit code 1."
            ),
            "Command: ".to_owned(),
            "tool output tool error".to_owned(),
        ] {
            assert!(flat.contains(&expected), "{}", outcome.stderr);
        }
    }
}

/// A signer that reports success without a package is an error.
#[test]
fn a_missing_package_is_an_error() {
    let fixture = Fixture::new();
    fixture.file("sdk/build-tools/35.0.0/fake-signer", "");
    let outcome = fixture.run(&format!(
        "set(CPACK_APK_APKSIGNER_EXECUTABLE \"{}\")",
        fixture.at("sdk/build-tools/35.0.0/fake-signer")
    ));
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .stderr
            .contains("CPack Error: APK package was not generated at '"),
        "{}",
        outcome.stderr
    );
}
