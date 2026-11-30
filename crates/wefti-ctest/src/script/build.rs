use std::path::Path;

use wefti_base::BString;
use wefti_eval::{CmdResult, Cx};
use wefti_expr::ExpandedArg;
use wefti_host::{Host, ProcessResult, RunOutput, Stream, path};

use crate::dart::Tag;
use crate::junit::{escape, write_file};

use super::{
    HandlerResult, absolute, configuration, directory, error, handler_process, prior_start,
    process_code, report_size, split_command, verbose, with_capture,
};

pub(super) fn ctest_build(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    with_capture(
        cx,
        args,
        &[
            b"TARGET",
            b"CONFIGURATION",
            b"FLAGS",
            b"NUMBER_ERRORS",
            b"NUMBER_WARNINGS",
            b"PARALLEL_LEVEL",
            b"PROJECT_NAME",
            b"PRESET",
            b"PRESETS_FILE",
        ],
        &[b"APPEND"],
        |cx, args| {
            let previous = prior_start();
            let build = directory(
                cx,
                args.value(b"BUILD"),
                b"CTEST_BINARY_DIRECTORY",
                previous.as_ref().map(|start| start.build.as_path()),
            )?;
            let source = previous.as_ref().map_or_else(
                || {
                    absolute(
                        &cx.host().initial_cwd(),
                        &cx.var_or_empty(b"CTEST_SOURCE_DIRECTORY"),
                    )
                },
                |start| start.source.clone(),
            );
            let preset =
                super::preset::select(cx, args, &source, wefti_presets::PresetKind::Build)?;
            let custom = cx.var_or_empty(b"CTEST_BUILD_COMMAND");
            let (cwd, command) = if let Some(custom) = custom_command(preset.is_some(), &custom) {
                (build.clone(), split_command(cx, custom)?)
            } else {
                let config = args
                    .value(b"CONFIGURATION")
                    .cloned()
                    .or_else(|| setting(cx, b"CTEST_BUILD_CONFIGURATION"))
                    .or_else(|| setting(cx, b"CTEST_CONFIGURATION_TYPE"))
                    .unwrap_or_default();
                let mut command = vec![cx.var_or_empty(b"CMAKE_COMMAND"), "--build".into()];
                let cwd = if let Some(preset) = preset {
                    preset.append_to(&mut command);
                    if !config.is_empty() {
                        command.extend(["--config".into(), config]);
                    }
                    source.clone()
                } else {
                    let config = if config.is_empty() {
                        "Release".into()
                    } else {
                        config
                    };
                    command.extend([".".into(), "--config".into(), config]);
                    build.clone()
                };
                if args.flag(b"PARALLEL_LEVEL") {
                    command.push("--parallel".into());
                    command.extend(args.value(b"PARALLEL_LEVEL").cloned());
                }
                let target = args
                    .value(b"TARGET")
                    .cloned()
                    .unwrap_or_else(|| cx.var_or_empty(b"CTEST_BUILD_TARGET"));
                if !target.is_empty() {
                    command.extend(["--target".into(), target]);
                }
                let flags = args
                    .value(b"FLAGS")
                    .cloned()
                    .unwrap_or_else(|| cx.var_or_empty(b"CTEST_BUILD_FLAGS"));
                if !flags.is_empty() {
                    command.push("--".into());
                    command.extend(split_command(cx, &flags)?);
                }
                (cwd, command)
            };
            let log = verbose() && !args.flag(b"QUIET");
            if log {
                cx.host().write_out(Stream::Stdout, b"Build project\n");
            }
            let command_line = render_command(&command);
            let launchers = cx.var_is_on(b"CTEST_USE_LAUNCHERS");
            let start = cx.host().now();
            let output = handler_process(cx, args, cwd.clone(), &build, command.clone())?;
            let code = process_code(&output).unwrap_or(-1);
            let launch = launchers.then(|| crate::launch::diagnostics(cx.host(), &build, start));
            let (errors, warnings, abnormal) = diagnostics(&output, code, launch.as_deref());
            args.set(cx, b"NUMBER_ERRORS", errors.to_string());
            args.set(cx, b"NUMBER_WARNINGS", warnings.to_string());
            if code != 0 {
                cx.host()
                    .write_out(Stream::Stderr, b"Error(s) when building project\n");
            }
            if log {
                report_size(cx.host(), &output);
            }
            if verbose() {
                cx.host().write_out(
                    Stream::Stdout,
                    format!("   {errors} Compiler errors\n   {warnings} Compiler warnings\n")
                        .as_bytes(),
                );
            }
            let config = configuration(cx, &build, Some(&source))?;
            let tag = previous
                .as_ref()
                .map(|start| start.tag.clone())
                .or_else(|| Tag::read(cx.host(), &build).ok());
            if let Some(tag) = tag {
                write_build_report(
                    cx.host(),
                    &build,
                    &tag,
                    BuildReport {
                        source: &source,
                        config: &config,
                        command: &command_line,
                        cwd: &cwd,
                        arguments: &command,
                        output: &output,
                        start,
                        code,
                        errors,
                        warnings,
                        abnormal,
                        launch: launch.as_deref(),
                    },
                )
                .map_err(error)?;
            }
            Ok(HandlerResult {
                code,
                capture_error: code != 0 || errors > 0,
            })
        },
    )
}

pub(crate) fn custom_command(preset: bool, command: &[u8]) -> Option<&[u8]> {
    (!preset && !command.is_empty()).then_some(command)
}

pub(crate) fn diagnostics(
    output: &RunOutput,
    code: i32,
    launch: Option<&str>,
) -> (usize, usize, bool) {
    let abnormal = matches!(output.results.last(), Some(ProcessResult::Signaled(_)))
        || cfg!(unix) && (129..=192).contains(&code);
    if let Some(launch) = launch {
        let errors = launch.matches("<Failure type=\"Error\">").count();
        let warnings = launch.matches("<Failure type=\"Warning\">").count();
        return (
            errors.max(usize::from(code != 0 || abnormal)),
            warnings,
            abnormal,
        );
    }
    let mut errors = 0;
    let mut warnings = 0;
    for line in output
        .stdout
        .split(|&byte| byte == b'\n')
        .chain(output.stderr.split(|&byte| byte == b'\n'))
    {
        let text = String::from_utf8_lossy(line).to_ascii_lowercase();
        errors += usize::from(text.contains("error:") || text.contains(" error "));
        warnings += usize::from(text.contains("warning:") || text.contains(" warning "));
    }
    (
        errors.max(usize::from(abnormal)),
        warnings + usize::from(code != 0),
        abnormal,
    )
}

fn setting(cx: &Cx<'_>, name: &[u8]) -> Option<BString> {
    let value = cx.var_or_empty(name);
    (!value.is_empty()).then_some(value)
}

pub(crate) fn render_command(command: &[BString]) -> String {
    use std::fmt::Write as _;
    let mut line = String::new();
    for arg in command {
        if !line.is_empty() {
            line.push(' ');
        }
        if arg.starts_with(b"--") {
            let _ = write!(line, "{arg}");
        } else {
            let _ = write!(line, "\"{arg}\"");
        }
    }
    line
}

pub(crate) struct BuildReport<'a> {
    pub(crate) source: &'a Path,
    pub(crate) config: &'a crate::dart::Configuration,
    pub(crate) command: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) arguments: &'a [BString],
    pub(crate) output: &'a RunOutput,
    pub(crate) start: wefti_host::FileTime,
    pub(crate) code: i32,
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
    pub(crate) abnormal: bool,
    pub(crate) launch: Option<&'a str>,
}

pub(crate) fn write_build_report(
    host: &dyn Host,
    dir: &Path,
    tag: &Tag,
    report: BuildReport<'_>,
) -> Result<(), String> {
    use std::fmt::Write as _;
    let file = dir.join("Testing").join(tag.stamp()).join("Build.xml");
    let name = escape(&report.config.build_name, true);
    let site = escape(&report.config.site, true);
    let stamp = escape(format!("{}-{}", tag.stamp(), tag.track).as_bytes(), true);
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Site BuildName=\"{name}\" BuildStamp=\"{stamp}\" Name=\"{site}\""
    );
    if !report.config.change_id.is_empty() {
        let id = escape(&report.config.change_id, true);
        let _ = write!(xml, " ChangeId=\"{id}\"");
    }
    xml.push_str(">\n");
    crate::dart::write_subprojects(&mut xml, &report.config.labels_for_subprojects);
    let command = escape(report.command.as_bytes(), false);
    let stdout = escape(&report.output.stdout, false);
    let stderr = escape(&report.output.stderr, false);
    let source = escape(&path::from_native(report.source), false);
    let binary = escape(&path::from_native(dir), false);
    let _ = write!(
        xml,
        "<Build>\n<StartBuildTime>{}</StartBuildTime>\n<BuildCommand>{command}</BuildCommand>\n<SourceDirectory>{source}</SourceDirectory>\n<BinaryDirectory>{binary}</BinaryDirectory>\n",
        report.start.secs
    );
    for line in report
        .launch
        .is_none()
        .then_some([
            report.output.stdout.as_slice(),
            report.output.stderr.as_slice(),
        ])
        .into_iter()
        .flatten()
        .flat_map(|output| output.split(|&byte| byte == b'\n'))
    {
        let lower = line.to_ascii_lowercase();
        let diagnostic = if lower.windows(6).any(|part| part == b"error:") {
            "Error"
        } else if lower.windows(8).any(|part| part == b"warning:") {
            "Warning"
        } else {
            continue;
        };
        let text = escape(line, false);
        let _ = writeln!(xml, "<{diagnostic}><Text>{text}</Text></{diagnostic}>");
    }
    if let Some(instrumentation) =
        crate::dashboard::instrumentation_xml::Instrumentation::load(host, dir)
    {
        xml.push_str(&instrumentation.build(host, dir, report.start.secs));
    }
    if let Some(launch) = report.launch {
        xml.push_str(launch);
        if (report.code != 0 || report.abnormal) && !launch.contains("<Failure type=\"Error\">") {
            crate::launch::build_failure(&mut xml, report.cwd, report.arguments, report.output);
        }
    } else if report.abnormal {
        xml.push_str("<Failure type=\"Error\"><Result>Terminated abnormally</Result></Failure>\n");
    }
    let _ = writeln!(xml, "<Log>{stdout}{stderr}</Log>");
    let _ = writeln!(
        xml,
        "<BuildStatus>{}</BuildStatus>\n<ErrorCount>{}</ErrorCount>\n<WarningCount>{}</WarningCount>\n<EndBuildTime>{}</EndBuildTime>\n</Build></Site>",
        report.code,
        report.errors,
        report.warnings,
        host.now().secs
    );
    write_file(host, &file, xml.as_bytes()).map_err(|failure| failure.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_mode_uses_only_records_and_reports_unrecorded_failure() {
        let mut output = RunOutput {
            stdout: b"driver.c:1: warning: raw output\n".to_vec(),
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        };
        assert_eq!(diagnostics(&output, 0, None), (0, 1, false));
        assert_eq!(diagnostics(&output, 0, Some("")), (0, 0, false));
        let warning = "<Failure type=\"Warning\"><Result><StdOut>driver.c:1: warning: raw output</StdOut></Result></Failure>";
        assert_eq!(diagnostics(&output, 0, Some(warning)), (0, 1, false));
        assert_eq!(diagnostics(&output, 2, Some("")), (1, 0, false));
        output.results = vec![ProcessResult::Exited(2)];
        let mut xml = String::new();
        crate::launch::build_failure(
            &mut xml,
            Path::new("/work"),
            &["builder".into(), "arg with spaces".into()],
            &output,
        );
        assert!(xml.contains("<WorkingDirectory>/work</WorkingDirectory>"));
        assert!(xml.contains("<Argument>builder</Argument>\n<Argument>arg with spaces</Argument>"));
        assert!(
            xml.contains(
                "<StdOut>[CTest: warning matched] driver.c:1: warning: raw output</StdOut>"
            )
        );
        assert!(xml.contains("<ExitCondition>2</ExitCondition>"));
        output.results = vec![ProcessResult::Signaled(11)];
        assert_eq!(diagnostics(&output, -1, Some("")), (1, 0, true));
    }
}
