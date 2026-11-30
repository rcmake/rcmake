//! Skip the Ninja generation (F0) with a real Ninja and a real C compiler.
//!
//! The test does nothing when `ninja` or `cc` is not on `PATH`.

#![cfg(unix)]
#![allow(clippy::disallowed_methods)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RCMAKE: &str = env!("CARGO_BIN_EXE_rcmake");

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn available(program: &str, arg: &str) -> bool {
    Command::new(program)
        .arg(arg)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn run(command: &mut Command) -> io::Result<String> {
    let Output {
        status,
        stdout,
        stderr,
    } = command.env("RCMAKE_MEASURE_REPLAY", "1").output()?;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    if !status.success() {
        return Err(io::Error::other(format!(
            "{command:?} failed: {status}\n{stdout}\n{}",
            String::from_utf8_lossy(&stderr)
        )));
    }
    Ok(stdout)
}

fn decision(build: &Path) -> io::Result<String> {
    fs::read_to_string(build.join("CMakeFiles/rcmake/f0-result.v1.json"))
}

#[test]
fn ninja_reruns_a_skipped_generation_once_and_then_has_no_work() -> io::Result<()> {
    if !available("ninja", "--version") || !available("cc", "--version") {
        return Ok(());
    }
    let root = std::env::temp_dir().join(format!("rcmake-f0-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src"))?;
    let fixture = Fixture(root);
    let source = fixture.0.join("src");
    let build = fixture.0.join("build");
    let listfile = source.join("CMakeLists.txt");
    fs::write(
        &listfile,
        "cmake_minimum_required(VERSION 4.5)\nproject(f0 C)\nadd_executable(app main.c)\n",
    )?;
    fs::write(source.join("main.c"), "int main(void) { return 0; }\n")?;
    let configure = || {
        run(Command::new(RCMAKE)
            .arg("-S")
            .arg(&source)
            .arg("-B")
            .arg(&build)
            .args(["-G", "Ninja"]))
    };
    let ninja = || run(Command::new("ninja").arg("-C").arg(&build));
    let skipped = "{\"version\":1,\"f0_decision\":\"skip\",\"f0_reason\":null}\n";

    configure()?;
    assert!(build.join("CMakeFiles/rcmake/generation.v1.bin").is_file());
    ninja()?;
    // The first configure lists the make program finder as a rerun input.
    configure()?;
    ninja()?;
    let manifest = fs::read(build.join("build.ninja"))?;

    // A comment edit: Ninja runs the configure, which skips the generation.
    let mut text = fs::read_to_string(&listfile)?;
    text.push_str("# comment\n");
    fs::write(&listfile, text)?;
    let rerun = ninja()?;
    assert!(rerun.contains("Re-running CMake"), "{rerun}");
    assert!(
        rerun.contains("-- Build files have been written to:"),
        "{rerun}"
    );
    assert_eq!(decision(&build)?, skipped);
    assert_eq!(fs::read(build.join("build.ninja"))?, manifest);
    let idle = ninja()?;
    assert!(idle.contains("ninja: no work to do."), "{idle}");

    // A source edit does not change the generation.
    fs::write(source.join("main.c"), "int main(void) { return 1; }\n")?;
    let output = run(Command::new("touch").arg(&listfile))?;
    assert!(output.is_empty());
    let rerun = ninja()?;
    assert!(rerun.contains("Re-running CMake"), "{rerun}");
    assert!(rerun.contains("Building C object"), "{rerun}");
    assert_eq!(decision(&build)?, skipped);
    assert!(ninja()?.contains("ninja: no work to do."));

    // A deleted manifest forces the full generation.
    fs::remove_file(build.join("build.ninja"))?;
    configure()?;
    assert_eq!(
        decision(&build)?,
        "{\"version\":1,\"f0_decision\":\"full\",\"f0_reason\":\"stamps\",\
         \"f0_record_decision\":\"written\",\"f0_record_reason\":null}\n"
    );
    assert_eq!(fs::read(build.join("build.ninja"))?, manifest);
    assert!(ninja()?.contains("ninja: no work to do."));
    configure()?;
    assert_eq!(decision(&build)?, skipped);
    Ok(())
}
