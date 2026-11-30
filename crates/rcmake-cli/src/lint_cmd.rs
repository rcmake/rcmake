//! Native `rcmake lint` subcommand.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_host::{discover_cmake_root, FileKind, Follow, Host, ReadRange, Stream};
use rcmake_language_tools::config::ConfigCache;
use rcmake_language_tools::discovery::{
    discover_files_with_config, write_atomic_checked, DiscoveryLimits, FileStamp, ProjectRootCache,
};
use rcmake_language_tools::fmt::{unified_diff, DEFAULT_MAX_DIFF_BYTES};
use rcmake_language_tools::lint::{
    apply_fixes, lint_bytes, render_terminal, sort_and_dedup_findings, to_sarif_document, Finding,
    FixOptions, FixSafety, HostWorkspaceReader, LintLimits, Severity, ALL_RULES,
};

const MAX_TOTAL_READ_BYTES: usize = 256 * 1024 * 1024;
const MAX_TOTAL_FINDINGS: usize = 16_384;

#[derive(Clone, Copy)]
struct LintRunBudget {
    max_total_read_bytes: usize,
    max_total_findings: usize,
}

impl Default for LintRunBudget {
    fn default() -> Self {
        Self {
            max_total_read_bytes: MAX_TOTAL_READ_BYTES,
            max_total_findings: MAX_TOTAL_FINDINGS,
        }
    }
}

const USAGE: &str = "\
Usage: rcmake lint [OPTIONS] [PATHS...]

Run static lint rules on CMakeLists.txt and *.cmake files.

Options:
  --fix            Apply safe automatic fixes in place, then report remaining findings
  --unsafe-fixes   Also apply fixes that can change behavior (with --fix, --dry-run, or --diff)
  --dry-run        Report what --fix would change without writing files
  --diff           Print the fixes as a unified diff without writing files
  --sarif          Emit SARIF 2.1.0 JSON to standard output
  --deny-warnings  Exit with status 1 on warnings as well as errors
  --list-rules     List all available lint rules with default severities and exit
  -h, --help       Show this help message

Configuration:
  Nearest ancestor .rcmake.toml (up to project root) configures top-level
  exclude = [...], [lint] disable = [...], and [lint.severity] overrides.

Exit codes:
  0  No error findings (and no warnings when --deny-warnings is set)
  1  One or more error findings (or warnings with --deny-warnings), or with
     --dry-run/--diff, one or more fixes to apply
  2  Invalid CLI usage, configuration error, budget exhaustion, or I/O failure
";

/// How `rcmake lint` handles automatic fixes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FixMode {
    /// Report findings only.
    #[default]
    Off,
    /// `--fix`: write fixed files.
    Write,
    /// `--dry-run`: count fixes without writing.
    DryRun,
    /// `--diff`: print fixes as a unified diff without writing.
    Diff,
}

#[derive(Default)]
struct LintCliArgs {
    sarif: bool,
    deny_warnings: bool,
    list_rules: bool,
    help: bool,
    fix: bool,
    unsafe_fixes: bool,
    dry_run: bool,
    diff: bool,
    operands: Vec<PathBuf>,
}

impl LintCliArgs {
    /// Validate flag combinations and return the fix mode.
    fn fix_mode(&self) -> Result<FixMode, String> {
        let mode = match (self.fix, self.dry_run, self.diff) {
            (false, false, false) => FixMode::Off,
            (true, false, false) => FixMode::Write,
            (false, true, false) => FixMode::DryRun,
            (false, false, true) => FixMode::Diff,
            _ => {
                return Err(
                    "rcmake lint: --fix, --dry-run, and --diff cannot be combined; choose one.\n"
                        .into(),
                );
            }
        };
        if self.unsafe_fixes && mode == FixMode::Off {
            return Err(
                "rcmake lint: --unsafe-fixes requires --fix, --dry-run, or --diff.\n".into(),
            );
        }
        if self.sarif && mode == FixMode::Diff {
            return Err("rcmake lint: --diff cannot be combined with --sarif.\n".into());
        }
        Ok(mode)
    }
}

/// Fix counts across all linted files.
#[derive(Default)]
struct FixTotals {
    applied: usize,
    applied_safe: usize,
    applied_unsafe: usize,
    files_changed: usize,
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn render_fix_summary(
    mode: FixMode,
    include_unsafe: bool,
    totals: &FixTotals,
    remaining: &[Finding],
) -> String {
    let (verb, remain) = if mode == FixMode::Write {
        ("Fixed", "remain")
    } else {
        ("Would fix", "would remain")
    };
    let mut out = format!(
        "{verb} {} ({} safe, {} unsafe) in {}; {} {remain}.",
        plural(totals.applied, "finding"),
        totals.applied_safe,
        totals.applied_unsafe,
        plural(totals.files_changed, "file"),
        remaining.len(),
    );
    let unsafe_available = remaining
        .iter()
        .filter(|f| {
            f.fix
                .as_ref()
                .is_some_and(|x| x.safety == FixSafety::Unsafe)
        })
        .count();
    if !include_unsafe && unsafe_available > 0 {
        let noun = if unsafe_available == 1 {
            "fix"
        } else {
            "fixes"
        };
        out.push_str(&format!(
            " {unsafe_available} more {noun} available with --unsafe-fixes."
        ));
    }
    out.push('\n');
    out
}

fn parse_args(args: &[BString]) -> Result<LintCliArgs, String> {
    let mut parsed = LintCliArgs::default();
    let mut positional_only = false;
    for arg in args {
        let bytes = arg.as_slice();
        if !positional_only && bytes == b"--" {
            positional_only = true;
            continue;
        }
        if !positional_only && bytes.starts_with(b"-") {
            match bytes {
                b"--sarif" => parsed.sarif = true,
                b"--fix" => parsed.fix = true,
                b"--unsafe-fixes" => parsed.unsafe_fixes = true,
                b"--dry-run" => parsed.dry_run = true,
                b"--diff" => parsed.diff = true,
                b"--deny-warnings" => parsed.deny_warnings = true,
                b"--list-rules" => parsed.list_rules = true,
                b"-h" | b"--help" => parsed.help = true,
                _ => {
                    return Err(format!(
                        "rcmake lint: unknown option '{}'. Run 'rcmake lint --help' for usage.\n",
                        String::from_utf8_lossy(bytes)
                    ));
                }
            }
            continue;
        }
        parsed.operands.push(rcmake_host::path::to_native(bytes));
    }
    Ok(parsed)
}

fn render_rule_list() -> String {
    let mut out = String::new();
    for rule in ALL_RULES {
        let info = rule.info();
        out.push_str(&format!(
            "{:<30} {:<8} {}\n",
            info.id,
            info.default_severity.as_str(),
            info.short_description
        ));
    }
    out
}

/// Execute `rcmake lint`.
pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    run_with_budgets(
        args,
        host,
        DiscoveryLimits::default(),
        LintLimits::default(),
        LintRunBudget::default(),
    )
}

fn run_with_budgets(
    args: &[BString],
    host: Arc<dyn Host>,
    discovery_limits: DiscoveryLimits,
    limits: LintLimits,
    run_budget: LintRunBudget,
) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            host.write_out(Stream::Stderr, msg.as_bytes());
            return 2;
        }
    };
    if parsed.help {
        host.write_out(Stream::Stdout, USAGE.as_bytes());
        return 0;
    }
    if parsed.list_rules {
        host.write_out(Stream::Stdout, render_rule_list().as_bytes());
        return 0;
    }
    let fix_mode = match parsed.fix_mode() {
        Ok(mode) => mode,
        Err(msg) => {
            host.write_out(Stream::Stderr, msg.as_bytes());
            return 2;
        }
    };
    let fix_options = FixOptions {
        include_unsafe: parsed.unsafe_fixes,
    };

    let cwd = host.initial_cwd();
    let mut cfg_cache = ConfigCache::default();
    let mut root_cache = ProjectRootCache::default();
    let files = match discover_files_with_config(
        host.as_ref(),
        &cwd,
        &parsed.operands,
        &discovery_limits,
        &mut cfg_cache,
        &mut root_cache,
    ) {
        Ok(files) => files,
        Err(err) => {
            let msg = format!("rcmake lint: {}: {}\n", err.path.display(), err.message);
            host.write_out(Stream::Stderr, msg.as_bytes());
            return 2;
        }
    };

    let bundled_modules = discover_cmake_root(host.as_ref(), None)
        .1
        .map(|root| root.join("Modules"));

    let mut all_findings: Vec<Finding> = Vec::new();
    let mut totals = FixTotals::default();
    let mut diff_out: Vec<u8> = Vec::new();
    let mut any_tool_error = false;
    let mut total_read_bytes = 0usize;
    let mut analyzed_files = 0usize;

    // Precompute readable roots so project-local static includes work across all operands.
    let mut roots_set = BTreeSet::new();
    roots_set.insert(root_cache.infer(host.as_ref(), &cwd, &cwd));
    let mut file_roots: Vec<PathBuf> = Vec::with_capacity(files.len());
    for path in &files {
        let dir = path.parent().unwrap_or(&cwd);
        let root = root_cache.infer(host.as_ref(), dir, &cwd);
        roots_set.insert(root.clone());
        file_roots.push(root);
    }

    let reader = HostWorkspaceReader::new(
        host.as_ref(),
        roots_set.into_iter().collect(),
        bundled_modules,
    );

    let total_files = files.len();
    for (idx, (path, root)) in files.iter().zip(&file_roots).enumerate() {
        if all_findings.len() >= run_budget.max_total_findings {
            any_tool_error = true;
            let msg = format!(
                "rcmake lint: stopped after reaching the {} finding budget ({analyzed_files} of {total_files} files analyzed).\n",
                run_budget.max_total_findings
            );
            host.write_out(Stream::Stderr, msg.as_bytes());
            break;
        }

        let dir = path.parent().unwrap_or(&cwd);
        let resolved_cfg = match cfg_cache.resolve(host.as_ref(), dir, Some(root)) {
            Ok(cfg) => cfg,
            Err(err) => {
                any_tool_error = true;
                let msg = format!("rcmake lint: configuration error: {err}\n");
                host.write_out(Stream::Stderr, msg.as_bytes());
                continue;
            }
        };

        // `--fix` replaces the file, so it inspects the link itself and never follows it.
        let meta_result = if fix_mode == FixMode::Write {
            host.metadata_fresh(path, Follow::No)
        } else {
            host.metadata(path, Follow::Yes)
        };
        let meta = match meta_result {
            Ok(meta) if meta.kind == FileKind::File => meta,
            Ok(meta) if meta.kind == FileKind::Symlink => {
                any_tool_error = true;
                let msg = format!(
                    "rcmake lint: {}: refusing to fix a symbolic link in place; fix the target file directly.\n",
                    path.display()
                );
                host.write_out(Stream::Stderr, msg.as_bytes());
                continue;
            }
            Ok(_) => {
                any_tool_error = true;
                let msg = format!(
                    "rcmake lint: {}: path is not a regular file.\n",
                    path.display()
                );
                host.write_out(Stream::Stderr, msg.as_bytes());
                continue;
            }
            Err(err) => {
                any_tool_error = true;
                let msg = format!("rcmake lint: {}: cannot stat file: {err}\n", path.display());
                host.write_out(Stream::Stderr, msg.as_bytes());
                continue;
            }
        };
        if meta.len > limits.max_input_bytes as u64 {
            any_tool_error = true;
            let msg = format!(
                "rcmake lint: {}: file exceeds the {} byte limit.\n",
                path.display(),
                limits.max_input_bytes
            );
            host.write_out(Stream::Stderr, msg.as_bytes());
            continue;
        }
        let file_size = usize::try_from(meta.len).unwrap_or(usize::MAX);
        if total_read_bytes.saturating_add(file_size) > run_budget.max_total_read_bytes {
            any_tool_error = true;
            let msg = format!(
                "rcmake lint: stopped at {}: shared lint input budget ({} bytes) exceeded ({analyzed_files} of {total_files} files analyzed).\n",
                path.display(),
                run_budget.max_total_read_bytes
            );
            host.write_out(Stream::Stderr, msg.as_bytes());
            break;
        }
        total_read_bytes = total_read_bytes.saturating_add(file_size);

        let bytes = match host.read(
            path,
            ReadRange::All {
                limit: limits.max_input_bytes as u64,
            },
        ) {
            Ok(bytes) => bytes,
            Err(err) => {
                any_tool_error = true;
                let msg = format!(
                    "rcmake lint: {}: failed to read file: {err}\n",
                    path.display()
                );
                host.write_out(Stream::Stderr, msg.as_bytes());
                continue;
            }
        };

        let remaining_findings = run_budget
            .max_total_findings
            .saturating_sub(all_findings.len());
        let file_limits = LintLimits {
            max_findings: limits.max_findings.min(remaining_findings),
            ..limits
        };

        let outcome = if fix_mode == FixMode::Off {
            lint_bytes(
                path,
                &bytes,
                &resolved_cfg.config.lint,
                &file_limits,
                &reader,
                Some(root),
            )
            .map(|r| (r.findings, r.findings_truncated, r.scope_truncated))
            .map_err(|err| err.to_string())
        } else {
            apply_fixes(
                path,
                &bytes,
                &resolved_cfg.config.lint,
                &file_limits,
                &reader,
                Some(root),
                fix_options,
            )
            .map_err(|err| err.to_string())
            .and_then(|res| {
                if res.changed {
                    match fix_mode {
                        FixMode::Write => {
                            write_atomic_checked(
                                host.as_ref(),
                                path,
                                &FileStamp::from_metadata(&meta),
                                &res.output,
                            )
                            .map_err(|err| format!("failed to write fixed file: {err}"))?;
                        }
                        FixMode::Diff => {
                            let budget = DEFAULT_MAX_DIFF_BYTES.saturating_sub(diff_out.len());
                            if budget > 0 {
                                let shown = path.strip_prefix(&cwd).unwrap_or(path);
                                diff_out.extend(unified_diff(
                                    &shown.display().to_string(),
                                    &bytes,
                                    &res.output,
                                    budget,
                                ));
                            }
                        }
                        FixMode::DryRun | FixMode::Off => {}
                    }
                    totals.files_changed += 1;
                }
                totals.applied += res.applied;
                totals.applied_safe += res.applied_safe;
                totals.applied_unsafe += res.applied_unsafe;
                Ok((res.remaining, res.findings_truncated, res.scope_truncated))
            })
        };

        match outcome {
            Ok((findings, findings_truncated, scope_truncated)) => {
                analyzed_files += 1;
                all_findings.extend(findings);
                if scope_truncated {
                    any_tool_error = true;
                    let msg = format!(
                        "rcmake lint: {}: scope tracking reached a resource limit; analysis for this file may be incomplete.\n",
                        path.display()
                    );
                    host.write_out(Stream::Stderr, msg.as_bytes());
                }
                if findings_truncated {
                    any_tool_error = true;
                    if all_findings.len() >= run_budget.max_total_findings {
                        let msg = format!(
                            "rcmake lint: stopped after reaching the {} finding budget ({analyzed_files} of {total_files} files analyzed).\n",
                            run_budget.max_total_findings
                        );
                        host.write_out(Stream::Stderr, msg.as_bytes());
                        break;
                    }
                    let msg = format!(
                        "rcmake lint: {}: findings truncated at the {} per-file limit.\n",
                        path.display(),
                        limits.max_findings
                    );
                    host.write_out(Stream::Stderr, msg.as_bytes());
                } else if all_findings.len() >= run_budget.max_total_findings
                    && idx + 1 < total_files
                {
                    any_tool_error = true;
                    let msg = format!(
                        "rcmake lint: stopped after reaching the {} finding budget ({analyzed_files} of {total_files} files analyzed).\n",
                        run_budget.max_total_findings
                    );
                    host.write_out(Stream::Stderr, msg.as_bytes());
                    break;
                }
            }
            Err(err) => {
                any_tool_error = true;
                let msg = format!("rcmake lint: {}: {err}\n", path.display());
                host.write_out(Stream::Stderr, msg.as_bytes());
            }
        }
    }

    sort_and_dedup_findings(&mut all_findings);

    if fix_mode == FixMode::Diff {
        if !diff_out.is_empty() {
            host.write_out(Stream::Stdout, &diff_out);
        }
    } else if parsed.sarif {
        let doc = to_sarif_document(&all_findings);
        let mut json = rcmake_json::write_styled(&doc, "  ");
        json.push(b'\n');
        host.write_out(Stream::Stdout, json.as_slice());
    } else {
        let rendered = render_terminal(&all_findings, Some(&cwd));
        if !rendered.is_empty() {
            host.write_out(Stream::Stdout, rendered.as_bytes());
        }
    }
    if fix_mode != FixMode::Off {
        // Keep standard output machine-readable for --sarif and --diff.
        let stream = if parsed.sarif || fix_mode == FixMode::Diff {
            Stream::Stderr
        } else {
            Stream::Stdout
        };
        let summary = render_fix_summary(fix_mode, parsed.unsafe_fixes, &totals, &all_findings);
        host.write_out(stream, summary.as_bytes());
    }

    let pending_fixes = matches!(fix_mode, FixMode::DryRun | FixMode::Diff) && totals.applied > 0;
    if any_tool_error {
        2
    } else if pending_fixes
        || all_findings.iter().any(|f| {
            f.severity == Severity::Error
                || (parsed.deny_warnings && f.severity == Severity::Warning)
        })
    {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rcmake_host::PureHost;

    use super::*;

    fn bargs(items: &[&str]) -> Vec<BString> {
        items.iter().map(|s| BString::from(*s)).collect()
    }

    fn stdout_str(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stdout).as_slice()).into_owned()
    }

    fn stderr_str(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stderr).as_slice()).into_owned()
    }

    #[test]
    fn lint_terminal_and_sarif_emit_identical_sorted_findings_and_honor_exit_codes() {
        let work = Path::new("/work");
        let host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        host.seed_file(
            &work.join("CMakeLists.txt"),
            b"project(Demo)\nset(CMAKE_BUILD_TYPE Release)\ninclude_directories(inc)\n",
        )
        .unwrap();
        host.seed_file(
            &work.join(".rcmake.toml"),
            b"[lint]\ndisable = [\"directory-options\"]\n[lint.severity]\nunguarded-build-type = \"error\"\n",
        )
        .unwrap();

        let code = run(None, &[], Arc::clone(&host) as Arc<dyn Host>);
        assert_eq!(code, 1);
        let terminal = stdout_str(&host);
        assert!(terminal.contains("error[unguarded-build-type]"));
        assert!(!terminal.contains("directory-options"));

        let sarif_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        sarif_host
            .seed_file(
                &work.join("CMakeLists.txt"),
                b"project(Demo)\nset(CMAKE_BUILD_TYPE Release)\ninclude_directories(inc)\n",
            )
            .unwrap();
        sarif_host
            .seed_file(
                &work.join(".rcmake.toml"),
                b"[lint]\ndisable = [\"directory-options\"]\n[lint.severity]\nunguarded-build-type = \"error\"\n",
            )
            .unwrap();
        let code = run(
            None,
            &bargs(&["--sarif"]),
            Arc::clone(&sarif_host) as Arc<dyn Host>,
        );
        assert_eq!(code, 1);
        let sarif = stdout_str(&sarif_host);
        let parsed =
            rcmake_json::parse(sarif.as_bytes(), &rcmake_json::ReadOptions::default()).unwrap();
        let compact = rcmake_json::write_compact(&parsed).to_string();
        assert!(compact.contains(r#""version":"2.1.0""#), "{compact}");
        assert!(
            compact.contains(r#""ruleId":"unguarded-build-type""#),
            "{compact}"
        );
        assert!(compact.contains(r#""level":"error""#), "{compact}");
        assert!(
            !compact.contains(r#""ruleId":"directory-options""#),
            "{compact}"
        );
    }

    #[test]
    fn lint_sarif_emits_valid_document_when_clean_and_exits_0() {
        let work = Path::new("/work");
        let host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        host.seed_file(
            &work.join("CMakeLists.txt"),
            b"cmake_minimum_required(VERSION 3.28)\nproject(Clean)\n",
        )
        .unwrap();
        let code = run(
            None,
            &bargs(&["--sarif"]),
            Arc::clone(&host) as Arc<dyn Host>,
        );
        assert_eq!(code, 0);
        let sarif = stdout_str(&host);
        let parsed =
            rcmake_json::parse(sarif.as_bytes(), &rcmake_json::ReadOptions::default()).unwrap();
        let compact = rcmake_json::write_compact(&parsed).to_string();
        assert!(compact.contains(r#""version":"2.1.0""#), "{compact}");
        assert!(compact.contains(r#""results":[]"#), "{compact}");
    }

    #[test]
    fn lint_exits_2_on_invalid_config() {
        let work = Path::new("/work");
        let host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        host.seed_file(&work.join("CMakeLists.txt"), b"project(Clean)\n")
            .unwrap();
        host.seed_file(
            &work.join(".rcmake.toml"),
            b"[lint]\ndisable = [\"nope\"]\n",
        )
        .unwrap();
        let code = run(None, &[], Arc::clone(&host) as Arc<dyn Host>);
        assert_eq!(code, 2);
        assert!(stderr_str(&host).contains("Unknown lint rule"));
    }

    #[test]
    fn lint_enforces_invocation_finding_and_input_byte_budgets_with_stderr_notice() {
        let work = Path::new("/work");
        let host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        for i in 0..4 {
            host.seed_file(
                &work.join(format!("mod_{i}.cmake")),
                b"cmake_policy(SET CMP0077 OLD)\ncmake_policy(SET CMP0077 OLD)\n",
            )
            .unwrap();
        }
        let code = run_with_budgets(
            &[],
            Arc::clone(&host) as Arc<dyn Host>,
            DiscoveryLimits::default(),
            LintLimits::default(),
            LintRunBudget {
                max_total_read_bytes: MAX_TOTAL_READ_BYTES,
                max_total_findings: 3,
            },
        );
        assert_eq!(code, 2);
        let err = stderr_str(&host);
        assert!(err.contains("finding budget"), "stderr={err}");
        let out = stdout_str(&host);
        assert_eq!(
            out.lines()
                .filter(|line| line.contains("[old-policy]"))
                .count(),
            3,
            "stdout={out}"
        );

        let byte_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        for i in 0..3 {
            byte_host
                .seed_file(
                    &work.join(format!("big_{i}.cmake")),
                    b"cmake_policy(SET CMP0077 OLD)\n",
                )
                .unwrap();
        }
        let byte_code = run_with_budgets(
            &[],
            Arc::clone(&byte_host) as Arc<dyn Host>,
            DiscoveryLimits::default(),
            LintLimits::default(),
            LintRunBudget {
                max_total_read_bytes: 40,
                max_total_findings: MAX_TOTAL_FINDINGS,
            },
        );
        assert_eq!(byte_code, 2);
        assert!(
            stderr_str(&byte_host).contains("shared lint input budget"),
            "stderr={}",
            stderr_str(&byte_host)
        );
    }

    #[test]
    fn lint_supports_list_rules_deny_warnings_and_exclude() {
        let work = Path::new("/work");
        let list_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        assert_eq!(
            run(
                None,
                &bargs(&["--list-rules"]),
                Arc::clone(&list_host) as Arc<dyn Host>,
            ),
            0
        );
        let rules_out = stdout_str(&list_host);
        for rule in ALL_RULES {
            assert!(rules_out.contains(rule.as_str()), "{rules_out}");
        }

        // Warning-only finding exits 0 normally, 1 with --deny-warnings.
        let warn_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        warn_host
            .seed_file(
                &work.join("CMakeLists.txt"),
                b"cmake_policy(SET CMP0077 OLD)\n",
            )
            .unwrap();
        assert_eq!(run(None, &[], Arc::clone(&warn_host) as Arc<dyn Host>), 0);

        let deny_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        deny_host
            .seed_file(
                &work.join("CMakeLists.txt"),
                b"cmake_policy(SET CMP0077 OLD)\n",
            )
            .unwrap();
        assert_eq!(
            run(
                None,
                &bargs(&["--deny-warnings"]),
                Arc::clone(&deny_host) as Arc<dyn Host>,
            ),
            1
        );

        // .rcmake.toml exclude skips matching files during lint discovery.
        let excl_host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        excl_host
            .seed_file(
                &work.join(".rcmake.toml"),
                b"exclude = [\"third_party/**\"]\n",
            )
            .unwrap();
        excl_host
            .seed_file(&work.join("CMakeLists.txt"), b"project(Clean)\n")
            .unwrap();
        excl_host
            .seed_file(
                &work.join("third_party/old.cmake"),
                b"cmake_policy(SET CMP0077 OLD)\n",
            )
            .unwrap();
        assert_eq!(
            run(
                None,
                &bargs(&["--deny-warnings"]),
                Arc::clone(&excl_host) as Arc<dyn Host>,
            ),
            0,
            "stdout={}",
            stdout_str(&excl_host)
        );
    }

    const FIXABLE: &[u8] = b"cmake_minimum_required(VERSION 3.20 FATAL_ERROR)\nproject(Demo)\nif(A)\nendif(A)\ncmake_policy(SET CMP0091 OLD)\n";

    fn fix_host(content: &[u8]) -> Arc<PureHost> {
        let work = Path::new("/work");
        let host = Arc::new(PureHost::new(work.into(), work.join("bin/rcmake")));
        host.seed_file(&work.join("CMakeLists.txt"), content)
            .unwrap();
        host
    }

    fn file_text(host: &PureHost) -> String {
        let bytes = host
            .read(
                Path::new("/work/CMakeLists.txt"),
                ReadRange::All { limit: 1 << 20 },
            )
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn lint_fix_writes_safe_fixes_and_reports_remaining_findings() {
        let host = fix_host(FIXABLE);
        let code = run(None, &bargs(&["--fix"]), Arc::clone(&host) as Arc<dyn Host>);
        assert_eq!(code, 0, "stderr={}", stderr_str(&host));
        assert_eq!(
            file_text(&host),
            "cmake_minimum_required(VERSION 3.20)\nproject(Demo)\nif(A)\nendif()\ncmake_policy(SET CMP0091 OLD)\n"
        );
        let out = stdout_str(&host);
        assert!(out.contains("CMakeLists.txt:5:"), "{out}");
        assert!(out.contains("[old-policy]"), "{out}");
        assert!(
            out.contains("Fixed 2 findings (2 safe, 0 unsafe) in 1 file; 1 remain."),
            "{out}"
        );
        assert!(
            out.contains("1 more fix available with --unsafe-fixes."),
            "{out}"
        );

        // A second run finds nothing more to fix.
        let again = Arc::clone(&host);
        assert_eq!(
            run(
                None,
                &bargs(&["--fix"]),
                Arc::clone(&again) as Arc<dyn Host>
            ),
            0
        );
        assert!(stdout_str(&again).contains("Fixed 0 findings"));
    }

    #[test]
    fn lint_unsafe_fixes_apply_behavior_changing_fixes_with_fix() {
        let host = fix_host(FIXABLE);
        let code = run(
            None,
            &bargs(&["--fix", "--unsafe-fixes", "--deny-warnings"]),
            Arc::clone(&host) as Arc<dyn Host>,
        );
        assert_eq!(code, 0, "stdout={}", stdout_str(&host));
        // OLD becomes NEW, and the now-redundant pin is removed in a later pass.
        assert_eq!(
            file_text(&host),
            "cmake_minimum_required(VERSION 3.20)\nproject(Demo)\nif(A)\nendif()\n"
        );
        assert!(
            stdout_str(&host).contains("Fixed 4 findings (3 safe, 1 unsafe) in 1 file; 0 remain."),
            "{}",
            stdout_str(&host)
        );
    }

    #[test]
    fn lint_dry_run_reports_without_writing_and_exits_1_when_fixes_exist() {
        let host = fix_host(FIXABLE);
        let code = run(
            None,
            &bargs(&["--dry-run"]),
            Arc::clone(&host) as Arc<dyn Host>,
        );
        assert_eq!(code, 1);
        assert_eq!(file_text(&host).as_bytes(), FIXABLE);
        assert!(
            stdout_str(&host)
                .contains("Would fix 2 findings (2 safe, 0 unsafe) in 1 file; 1 would remain."),
            "{}",
            stdout_str(&host)
        );

        let clean = fix_host(b"cmake_minimum_required(VERSION 3.20)\nproject(Clean)\n");
        assert_eq!(
            run(
                None,
                &bargs(&["--dry-run"]),
                Arc::clone(&clean) as Arc<dyn Host>
            ),
            0
        );
    }

    #[test]
    fn lint_diff_prints_unified_diff_without_writing() {
        let host = fix_host(FIXABLE);
        let code = run(
            None,
            &bargs(&["--diff", "--unsafe-fixes"]),
            Arc::clone(&host) as Arc<dyn Host>,
        );
        assert_eq!(code, 1);
        assert_eq!(file_text(&host).as_bytes(), FIXABLE);
        let out = stdout_str(&host);
        assert!(out.contains("--- a/CMakeLists.txt"), "{out}");
        assert!(out.contains("+++ b/CMakeLists.txt"), "{out}");
        assert!(out.contains("\n-endif(A)\n"), "{out}");
        assert!(out.contains("\n+endif()\n"), "{out}");
        assert!(out.contains("-cmake_policy(SET CMP0091 OLD)"), "{out}");
        assert!(
            !out.contains("[old-policy]"),
            "diff mode prints only the diff: {out}"
        );
        assert!(
            stderr_str(&host).contains("Would fix 4 findings"),
            "{}",
            stderr_str(&host)
        );

        let clean = fix_host(b"cmake_minimum_required(VERSION 3.20)\nproject(Clean)\n");
        assert_eq!(
            run(
                None,
                &bargs(&["--diff"]),
                Arc::clone(&clean) as Arc<dyn Host>
            ),
            0
        );
        assert!(stdout_str(&clean).is_empty());
    }

    #[test]
    fn lint_fix_with_sarif_keeps_stdout_valid_json() {
        let host = fix_host(FIXABLE);
        let code = run(
            None,
            &bargs(&["--fix", "--sarif"]),
            Arc::clone(&host) as Arc<dyn Host>,
        );
        assert_eq!(code, 0);
        let parsed = rcmake_json::parse(
            stdout_str(&host).as_bytes(),
            &rcmake_json::ReadOptions::default(),
        )
        .expect("stdout is pure SARIF JSON");
        let compact = rcmake_json::write_compact(&parsed).to_string();
        assert!(compact.contains(r#""ruleId":"old-policy""#), "{compact}");
        assert!(
            !compact.contains(r#""ruleId":"legacy-block-end-args""#),
            "{compact}"
        );
        assert!(stderr_str(&host).contains("Fixed 2 findings"));
    }

    #[test]
    fn lint_rejects_invalid_fix_flag_combinations() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["--unsafe-fixes"],
                "--unsafe-fixes requires --fix, --dry-run, or --diff",
            ),
            (&["--fix", "--diff"], "cannot be combined"),
            (&["--fix", "--dry-run"], "cannot be combined"),
            (&["--dry-run", "--diff"], "cannot be combined"),
            (
                &["--diff", "--sarif"],
                "--diff cannot be combined with --sarif",
            ),
        ];
        for &(args, expected) in cases {
            let host = fix_host(FIXABLE);
            let code = run(None, &bargs(args), Arc::clone(&host) as Arc<dyn Host>);
            assert_eq!(code, 2, "{args:?}");
            assert!(
                stderr_str(&host).contains(expected),
                "{args:?}: {}",
                stderr_str(&host)
            );
            assert_eq!(
                file_text(&host).as_bytes(),
                FIXABLE,
                "{args:?} must not write"
            );
        }
    }

    #[test]
    fn lint_fix_reports_parse_errors_and_leaves_file_unchanged() {
        let host = fix_host(b"project(Broken\n");
        let code = run(None, &bargs(&["--fix"]), Arc::clone(&host) as Arc<dyn Host>);
        assert_eq!(code, 2);
        assert_eq!(file_text(&host), "project(Broken\n");
        assert!(
            stderr_str(&host).contains("CMakeLists.txt"),
            "{}",
            stderr_str(&host)
        );
    }
}
