//! Align the APK with `zipalign` and sign it with `apksigner`.
//!
//! The passwords go to the tools through the environment. Other users could
//! read them from the process list if they were on the command line.

use std::path::{Path, PathBuf};

use rcmake_base::{BString, truth};
use rcmake_host::path::{from_native_cmake, to_native};

use super::super::installer::is_windows_host;
use super::build::{older_build_tools, run_java};
use super::sdk::{BuildTools, Jdk, Sdk};
use super::{Failure, Session, Tool};

const STORE_PASSWORD: &str = "CPACK_APK_KEYSTORE_PASSWORD";
const KEY_PASSWORD: &str = "CPACK_APK_KEY_PASSWORD";

/// The key that signs the package.
struct Key {
    keystore: PathBuf,
    store_password: BString,
    alias: BString,
    key_password: BString,
}

impl Key {
    /// Run a Java tool with the passwords in its environment.
    fn run(
        &self,
        session: &Session<'_>,
        jdk: &Jdk,
        description: &str,
        tool: &Tool,
    ) -> Result<(), Failure> {
        session.run(
            description,
            tool,
            &[
                ("JAVA_HOME", &jdk.home_value()),
                (STORE_PASSWORD, &self.store_password),
                (KEY_PASSWORD, &self.key_password),
            ],
        )
    }
}

/// `ANDROID_USER_HOME`, or else the `.android` directory of the user's home.
fn android_user_home(session: &Session<'_>) -> Option<PathBuf> {
    if let Some(home) = session
        .env_path("ANDROID_USER_HOME")
        .filter(|home| !home.is_empty())
    {
        return Some(session.cwd.join(to_native(&home)));
    }
    // On Windows, the JVM takes the profile directory, whatever `HOME` says.
    let variables: &[&str] = if is_windows_host(session.host) {
        &["ANDROID_SDK_HOME", "USERPROFILE", "HOME"]
    } else {
        &["ANDROID_SDK_HOME", "HOME"]
    };
    variables
        .iter()
        .filter_map(|name| session.env_path(name))
        .filter(|home| !home.is_empty())
        .map(|home| session.cwd.join(to_native(&home)))
        .find(|home| session.is_dir(home))
        .map(|home| home.join(".android"))
}

/// The debug keystore that the other Android tools use. It is created if needed,
/// so that incremental installs on a device continue to work.
fn debug_key(session: &Session<'_>, jdk: &Jdk) -> Result<Key, Failure> {
    let Some(home) = android_user_home(session) else {
        return Err(session.fail(
            1749,
            "CPack APK: Cannot determine the home directory to hold the default debug keystore.  Set CPACK_APK_KEYSTORE to a keystore of your own.",
        ));
    };
    let key = Key {
        keystore: home.join("debug.keystore"),
        store_password: "android".into(),
        alias: "androiddebugkey".into(),
        key_password: "android".into(),
    };
    if !session.exists(&key.keystore) {
        session.status(format_args!(
            "CPack APK: Generating a debug keystore at '{}'.",
            from_native_cmake(&key.keystore)
        ));
        session.host.create_dir_all(&home)?;
        key.run(
            session,
            jdk,
            "keytool",
            &Tool::new(jdk.keytool.clone())
                .args(["-genkeypair", "-keystore"])
                .path(&key.keystore)
                .args(["-storepass:env", STORE_PASSWORD, "-alias"])
                .arg(key.alias.clone())
                .args([
                    "-keypass:env",
                    KEY_PASSWORD,
                    "-keyalg",
                    "RSA",
                    "-keysize",
                    "2048",
                    "-validity",
                    "10000",
                    "-dname",
                    "CN=Android Debug,O=Android,C=US",
                ]),
        )?;
    }
    Ok(key)
}

/// The key of the configuration, or the debug key.
fn signing_key(session: &Session<'_>, jdk: &Jdk) -> Result<Key, Failure> {
    let key = match session.path_var(b"CPACK_APK_KEYSTORE") {
        None => debug_key(session, jdk)?,
        Some(keystore) => {
            if !session.exists(&keystore) {
                return Err(session.fail(
                    1777,
                    format!(
                        "CPack APK: CPACK_APK_KEYSTORE is set to '{}', which does not exist.",
                        from_native_cmake(&keystore)
                    ),
                ));
            }
            let store_password = BString::from(session.var(b"CPACK_APK_KEYSTORE_PASSWORD"));
            let Some(alias) = session.truthy(b"CPACK_APK_KEY_ALIAS") else {
                return Err(session.fail(
                    1783,
                    format!(
                        "CPack APK: CPACK_APK_KEY_ALIAS must name the key to sign with inside '{}'.",
                        from_native_cmake(&keystore)
                    ),
                ));
            };
            let key_password = session
                .cfg
                .get(b"CPACK_APK_KEY_PASSWORD")
                .map_or_else(|| store_password.clone(), BString::from);
            Key {
                keystore,
                store_password,
                alias: alias.into(),
                key_password,
            }
        }
    };
    Ok(key)
}

/// Write the aligned and signed APK to `package`.
pub(super) fn align_and_sign(
    session: &Session<'_>,
    sdk: &Sdk,
    tools: &BuildTools,
    jdk: &Jdk,
    apk: &Path,
    package: &Path,
) -> Result<(), Failure> {
    let aligned = session.work.join("aligned.apk");
    let options = if session.defined(b"CPACK_APK_ZIPALIGN_OPTIONS") {
        session.list(b"CPACK_APK_ZIPALIGN_OPTIONS")
    } else if older_build_tools(sdk, "35") {
        // Build tools before version 35 only know 4 KB memory pages.
        ["-p", "-f", "4"].map(BString::from).to_vec()
    } else {
        // Devices with 16 KB pages can only map libraries that align to them.
        ["-P", "16", "-f", "4"].map(BString::from).to_vec()
    };
    run_java(
        session,
        jdk,
        "zipalign",
        &Tool::new(tools.zipalign.clone())
            .args(options)
            .path(apk)
            .path(&aligned),
    )?;

    let sign = session
        .cfg
        .get(b"CPACK_APK_SIGN")
        .is_none_or(|value| !truth::is_off(value));
    if !sign {
        session.host.rename(&aligned, package)?;
        session.warn(
            1712,
            format!(
                "CPack APK: '{}' is not signed and cannot be installed on a device as-is.",
                from_native_cmake(package)
            ),
        );
        return Ok(());
    }

    let key = signing_key(session, jdk)?;
    // `apksigner` reads the minimum API level from the manifest of the APK.
    key.run(
        session,
        jdk,
        "apksigner",
        &Tool::new(tools.apksigner.clone())
            .args(["sign", "--ks"])
            .path(&key.keystore)
            .args([
                "--ks-pass",
                "env:CPACK_APK_KEYSTORE_PASSWORD",
                "--ks-key-alias",
            ])
            .arg(key.alias.clone())
            .args(["--key-pass", "env:CPACK_APK_KEY_PASSWORD"])
            .args(session.list(b"CPACK_APK_APKSIGNER_EXTRA_OPTIONS"))
            .arg("--out")
            .path(package)
            .path(&aligned),
    )?;
    run_java(
        session,
        jdk,
        "apksigner verify",
        &Tool::new(tools.apksigner.clone())
            .arg("verify")
            .path(package),
    )
}
