// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use wefti_base::BString;
use wefti_host::{Host, Input, Output, ProcessResult, ReadRange, RunOutput, RunRequest, path};
use wefti_json::Value;
use wefti_resolve::query_ninja_cxx_dyndep;
use wefti_store::{Digest, InputStamp, TraceMemo};

use super::enable_language::{ninja_version_supported, parse_ninja_version};
#[cfg(test)]
use super::try_compile::active::admit_environment;
use super::try_compile::crosstree::{self, CrossTree, FactKey};
use super::try_compile::plan::{process_environment, process_environment_fingerprint};

/// Return whether `path` satisfies the native Ninja format check (canonical stem
/// `"ninja"` with ELF, Mach-O, or PE executable magic) rather than a shell or script
/// wrapper.
///
/// Format screening keeps script wrappers off the probe-cache path. A native binary at
/// an absolute path gives the same `--version` output in each working directory, so one
/// live run per binary digest and environment serves all directories. The binary digest
/// and version stay bound in probe identity and preflight stamps.
pub(super) fn is_native_ninja(host: &dyn Host, path: &Path) -> bool {
    if !path.file_stem().is_some_and(|name| name == "ninja") {
        return false;
    }
    host.read(
        path,
        ReadRange::Slice {
            offset: 0,
            len: Some(4),
        },
    )
    .is_ok_and(|bytes| {
        matches!(
            bytes.as_slice(),
            b"\x7fELF"
                | [b'M', b'Z', ..]
                | b"\xcf\xfa\xed\xfe"
                | b"\xfe\xed\xfa\xcf"
                | b"\xca\xfe\xba\xbe"
                | b"\xca\xfe\xba\xbf"
        )
    })
}

#[derive(Clone)]
pub(super) struct VerifiedNinja {
    pub(super) program: PathBuf,
    pub(super) digest: Digest,
    pub(super) env: Digest,
    pub(super) cwd: PathBuf,
    pub(super) output: RunOutput,
    pub(super) version: BString,
}

impl VerifiedNinja {
    pub(super) fn matches(&self, request: &RunRequest) -> bool {
        let [command] = request.pipeline.as_slice() else {
            return false;
        };
        if path::to_native(&command.program) != self.program
            || command.args.as_slice() != [BString::from("--version")]
            || request.cwd != self.cwd
            || request.stdin != Input::Null
            || request.stdout != Output::Capture
            || request.stderr != Output::Capture
            || request.tee
        {
            return false;
        }
        let mut env = request.env.clone();
        process_environment(&mut env);
        process_environment_fingerprint(&env) == self.env
    }

    pub(super) fn supports_cxx_dyndep(&self) -> bool {
        wefti_base::version::compare(&self.version, b"1.11") != std::cmp::Ordering::Less
    }
}

type NinjaKey = (PathBuf, Digest, Digest, PathBuf);

/// Return the facts key of one `ninja --version` run.
///
/// A native Ninja binary at an absolute path ignores its working directory for
/// `--version`: the binary digest and the environment fix the output. Thus the
/// key keeps `cwd` only for a relative program, which the directory can select.
fn ninja_key(program: PathBuf, digest: Digest, env: Digest, cwd: &Path) -> NinjaKey {
    let cwd = if program.is_absolute() {
        PathBuf::new()
    } else {
        cwd.to_path_buf()
    };
    (program, digest, env, cwd)
}

/// Return the cross-tree key of `program --version` for a native Ninja binary.
fn ninja_fact(
    facts: &CrossTree,
    program: &Path,
    digest: Digest,
    environment: &[(BString, BString)],
) -> FactKey {
    facts
        .key("ninja --version")
        .path(program)
        .digest(digest)
        .digest(crosstree::environment_digest(environment, true))
        .finish()
}

#[derive(Default)]
pub(super) struct BuildToolFacts {
    ninja: Mutex<BTreeMap<NinjaKey, Option<bool>>>,
    verified_ninja: Mutex<BTreeMap<NinjaKey, VerifiedNinja>>,
}

impl BuildToolFacts {
    pub(super) fn record_ninja(
        &self,
        program: PathBuf,
        digest: Digest,
        env: Digest,
        cwd: PathBuf,
        output: RunOutput,
        version: BString,
    ) -> VerifiedNinja {
        let entry = VerifiedNinja {
            program: program.clone(),
            digest,
            env,
            cwd: cwd.clone(),
            output,
            version,
        };
        let key = ninja_key(program, digest, env, &cwd);
        let mut ninja = self.ninja.lock().unwrap_or_else(PoisonError::into_inner);
        ninja.insert(key.clone(), Some(entry.supports_cxx_dyndep()));
        drop(ninja);
        let mut verified = self
            .verified_ninja
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        verified.insert(key, entry.clone());
        entry
    }

    /// Return the verified `ninja --version` result of another build directory
    /// from the cross-tree facts `facts`, and record it in this session.
    ///
    /// The key holds the program path, the binary digest, and the environment.
    /// The store checks the binary digest again before the hit. The caller must
    /// already require an absolute `program` that passes [`is_native_ninja`].
    pub(super) fn stored_ninja(
        &self,
        facts: &CrossTree,
        program: &Path,
        digest: Digest,
        env: Digest,
        environment: &[(BString, BString)],
        cwd: &Path,
    ) -> Option<VerifiedNinja> {
        let body = facts.get(&ninja_fact(facts, program, digest, environment))?;
        let output = crosstree::decode_output(body.get("output")?)?;
        if output.results != [ProcessResult::Exited(0)] {
            return None;
        }
        let version = parse_ninja_version(&output.stdout)?;
        if !ninja_version_supported(&version) {
            return None;
        }
        Some(self.record_ninja(
            program.to_path_buf(),
            digest,
            env,
            cwd.to_path_buf(),
            output,
            version,
        ))
    }

    /// Store a verified `ninja --version` result in the cross-tree facts `facts`.
    pub(super) fn store_ninja(
        &self,
        facts: &CrossTree,
        verified: &VerifiedNinja,
        environment: &[(BString, BString)],
    ) {
        let Some(output) = crosstree::encode_output(&verified.output) else {
            return;
        };
        let trace = vec![InputStamp::FileHash {
            path: verified.program.clone(),
            digest: verified.digest,
        }];
        facts.put(
            &ninja_fact(facts, &verified.program, verified.digest, environment),
            trace,
            Value::object_from([("output", output)]),
            Vec::new(),
        );
    }

    pub(super) fn get_verified_ninja(
        &self,
        program: &Path,
        digest: Digest,
        env: Digest,
        cwd: &Path,
    ) -> Option<VerifiedNinja> {
        let verified = self
            .verified_ninja
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // The record of another directory is valid in `cwd`. Rebind it, so that
        // a journal replay compares with the directory of this request.
        verified
            .get(&ninja_key(program.to_path_buf(), digest, env, cwd))
            .map(|found| VerifiedNinja {
                cwd: cwd.to_path_buf(),
                ..found.clone()
            })
    }

    #[cfg(test)]
    pub(super) fn sample_ninja(
        &self,
        host: &dyn Host,
        program: &Path,
        digest: Digest,
        env: Vec<(BString, BString)>,
        cwd: PathBuf,
    ) -> Option<VerifiedNinja> {
        if !program.is_absolute() || !admit_environment(&env) {
            return None;
        }
        let canonical = host.canonicalize(program).ok()?;
        if !is_native_ninja(host, &canonical) {
            return None;
        }
        self.sample_screened_ninja(host, None, program, digest, env, cwd)
    }

    /// Run `program --version` live in `cwd` and record the verified result.
    ///
    /// The caller must already require an absolute `program` that passes
    /// [`is_native_ninja`] and an environment that passes `admit_environment`.
    /// The binary digest after the run must equal `digest`. `memo` reuses the
    /// digest only while the file metadata and change time are unchanged.
    pub(super) fn sample_screened_ninja(
        &self,
        host: &dyn Host,
        memo: Option<&TraceMemo>,
        program: &Path,
        digest: Digest,
        mut env: Vec<(BString, BString)>,
        cwd: PathBuf,
    ) -> Option<VerifiedNinja> {
        process_environment(&mut env);
        let env_digest = process_environment_fingerprint(&env);
        if let Some(found) = self.get_verified_ninja(program, digest, env_digest, &cwd) {
            return Some(found);
        }
        let request = RunRequest {
            pipeline: vec![wefti_host::CommandSpec {
                program: path::from_native(program),
                args: vec!["--version".into()],
            }],
            cwd: cwd.clone(),
            env,
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(std::time::Duration::from_secs(5)),
            tee: false,
            default_error_mode: false,
        };
        let output = host.run_bounded(&request, 4096).ok()?;
        if output.results != [ProcessResult::Exited(0)] {
            return None;
        }
        let version = parse_ninja_version(&output.stdout)?;
        if !ninja_version_supported(&version) {
            return None;
        }
        let after = memo.map_or_else(
            || wefti_store::file_digest(host, program),
            |memo| memo.file_digest(host, program),
        );
        if after.ok()? != digest {
            return None;
        }
        Some(self.record_ninja(
            program.to_path_buf(),
            digest,
            env_digest,
            cwd,
            output,
            version,
        ))
    }

    pub(super) fn ninja_cxx_dyndep(
        &self,
        host: &dyn Host,
        request: &RunRequest,
        program: PathBuf,
        binary: Digest,
        environment: Digest,
    ) -> Option<bool> {
        if let Some(verified) = self.get_verified_ninja(&program, binary, environment, &request.cwd)
        {
            return Some(verified.supports_cxx_dyndep());
        }
        let mut ninja = self.ninja.lock().unwrap_or_else(PoisonError::into_inner);
        *ninja
            .entry(ninja_key(program, binary, environment, &request.cwd))
            .or_insert_with(|| query_ninja_cxx_dyndep(host, request))
    }
}

#[cfg(all(test, unix))]
mod crosstree_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wefti_eval::ProbeCacheMode;
    use wefti_host::{HostError, HostResult};

    use super::*;
    use crate::configure::try_compile::crosstree::test_support::{darwin_host, program, runtime};

    const NINJA: &str = "/tools/ninja";

    #[test]
    fn a_verified_ninja_version_serves_a_new_build_directory() -> HostResult<()> {
        let host = darwin_host()?;
        program(&host, NINJA, b"\xcf\xfa\xed\xfeninja 1.12")?;
        let spawns = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&spawns);
        host.set_command_handler(move |_, request, _| {
            count.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                request.pipeline.first().map(|c| c.args.clone()),
                Some(vec!["--version".into()])
            );
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: b"1.12.1\n".to_vec(),
                ..RunOutput::default()
            })
        })?;
        let program = Path::new(NINJA);
        let facts = |build: &str| -> HostResult<CrossTree> {
            runtime(&host, build, ProbeCacheMode::ReadWrite)?
                .crosstree()
                .ok_or_else(|| HostError::unsupported("no facts"))
        };
        let mut env = host.env_all();
        process_environment(&mut env);
        let env_digest = process_environment_fingerprint(&env);
        let digest = wefti_store::file_digest(host.as_ref(), program)?;
        let first = BuildToolFacts::default();
        let verified = first
            .sample_ninja(
                host.as_ref(),
                program,
                digest,
                env.clone(),
                "/work/b1".into(),
            )
            .ok_or_else(|| HostError::unsupported("no sample"))?;
        first.store_ninja(&facts("/work/b1")?, &verified, &env);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        // A new session of another build directory runs no `ninja --version`.
        let second = BuildToolFacts::default();
        let stored = second
            .stored_ninja(
                &facts("/work/b2")?,
                program,
                digest,
                env_digest,
                &env,
                Path::new("/work/b2"),
            )
            .ok_or_else(|| HostError::unsupported("no stored result"))?;
        assert_eq!(stored.version, verified.version);
        assert_eq!(stored.output.stdout, verified.output.stdout);
        assert!(
            second
                .get_verified_ninja(program, digest, env_digest, Path::new("/work/b2"))
                .is_some()
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        // Another environment is another key.
        let mut other = env.clone();
        other.push(("NINJA_STATUS".into(), "[%f/%t] ".into()));
        assert!(
            BuildToolFacts::default()
                .stored_ninja(
                    &facts("/work/b3")?,
                    program,
                    digest,
                    env_digest,
                    &other,
                    Path::new("/work/b3")
                )
                .is_none()
        );
        // A changed binary fails the stored digest stamp.
        program_bytes(&host, b"\xcf\xfa\xed\xfeninja 1.13")?;
        assert!(
            BuildToolFacts::default()
                .stored_ninja(
                    &facts("/work/b4")?,
                    program,
                    digest,
                    env_digest,
                    &env,
                    Path::new("/work/b4")
                )
                .is_none()
        );
        Ok(())
    }

    fn program_bytes(host: &wefti_host::PureHost, bytes: &[u8]) -> HostResult<()> {
        program(host, NINJA, bytes)
    }
}
