use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;

use jiff::{Timestamp, fmt::strtime, tz::TimeZone};

use wefti_base::{BString, truth};
use wefti_diag::{Backtrace, Frame, FrameKind, PolicyStatus, RenderOptions, format_paragraphs};
use wefti_gen_common::{
    GenError,
    export::{
        EvaluatedGeneratedFile, FileGenerateContext, FileGenerateInput, FileGenerateNewline,
        FileGeneratePermissions, FileGenerateRequest, commit_generated_files,
        evaluate_generated_files,
    },
};
use wefti_genex::{ConfigId, EvalContext, EvalSite, GenexError, GenexHost, evaluate, parse};
use wefti_host::{Host, Stream, path::to_native};
use wefti_model::{DirId, ProjectModel, PropertyMap};
use wefti_resolve::{
    GenerationResult,
    file_sets::{file_generate_contexts, file_generate_policy},
    usage::{ObjectPaths, UsageResolver},
};

mod call_site;

use call_site::CallSitePolicies;

pub(super) fn write(
    model: &mut ProjectModel,
    result: &GenerationResult,
    host: &dyn Host,
    observer: Option<&super::skip::Observer<'_>>,
) -> Result<Vec<(usize, PathBuf)>, GenError> {
    wefti_commands::print_deferred_properties(model, result, host).map_err(GenError::Invalid)?;
    let evaluated = evaluate_requests(
        model,
        &result.configs,
        Some(result),
        host,
        false,
        None,
        None,
    )?;
    if let Some(observer) = observer {
        observer.set_filegen_commit(true);
    }
    let committed = commit_generated_files(&evaluated, host);
    if let Some(observer) = observer {
        observer.set_filegen_commit(false);
    }
    let generated = committed?;
    for path in generated {
        let bpath = wefti_host::path::from_native(&path);
        let normalized = wefti_base::path_lex::Lexical::new(&bpath).normalize();
        let dirs: Vec<DirId> = model
            .dirs()
            .filter(|(id, dir)| {
                *id == DirId::ROOT
                    || dir.source_props.contains_key(&normalized)
                    || wefti_base::path_lex::Lexical::new(&dir.binary_dir)
                        .prefix(wefti_base::path_lex::Lexical::new(&normalized))
            })
            .map(|(id, _)| id)
            .collect();
        for dir_id in dirs {
            model
                .dir_mut(dir_id)
                .source_props
                .entry(normalized.clone())
                .or_default()
                .set("__CMAKE_GENERATED_BY_CMAKE".into(), "1".into());
        }
    }
    if let Some((dir, path)) = result.file_generate_cycles.first() {
        return Err(generation_error(
            model,
            *dir,
            &format!(
                "Evaluation output file\n  \"{path}\"\ndepends on the sources of a target it is used in.  This is a dependency loop and is not allowed."
            ),
        ));
    }
    Ok(evaluated
        .into_iter()
        .map(|file| (file.request_index, file.path))
        .collect())
}

/// Evaluate and write only `changed` `file(GENERATE)` requests for a sound F0
/// `FileGenerateOnly` skip.
///
/// Returns `Err(())` before touching disk if any changed request uses `TARGET`,
/// `CMP0070 == Warn`, a target/clock/random/warning genex, fails evaluation, or
/// resolves to a different set of `(request_index, path)` outputs than recorded.
pub(super) fn write_subset(
    model: &ProjectModel,
    configs: &[ConfigId],
    host: &dyn Host,
    changed: &[usize],
    expected_outputs: &[(usize, PathBuf)],
) -> Result<Vec<PathBuf>, ()> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let unsafe_flag = Cell::new(false);
    let evaluated = evaluate_requests(
        model,
        configs,
        None,
        host,
        false,
        Some(changed),
        Some(&unsafe_flag),
    )
    .map_err(|_| ())?;
    if unsafe_flag.get() {
        return Err(());
    }
    let mut actual: Vec<(usize, PathBuf)> = Vec::with_capacity(evaluated.len());
    for file in &evaluated {
        let &orig_index = changed.get(file.request_index).ok_or(())?;
        actual.push((orig_index, file.path.clone()));
    }
    actual.sort_unstable();
    if actual != expected_outputs {
        return Err(());
    }
    commit_generated_files(&evaluated, host).map_err(|_| ())
}

/// Report expression errors when another part of generation has already failed.
pub(super) fn report_errors(model: &ProjectModel, configs: &[ConfigId], host: &dyn Host) {
    let _ = evaluate_requests(model, configs, None, host, true, None, None);
}

fn evaluate_requests(
    model: &ProjectModel,
    configs: &[ConfigId],
    result: Option<&GenerationResult>,
    host: &dyn Host,
    diagnostics_only: bool,
    subset: Option<&[usize]>,
    unsafe_for_partial: Option<&Cell<bool>>,
) -> Result<Vec<EvaluatedGeneratedFile>, GenError> {
    let props = &model.global.props;
    let Some(count) = props.get(b"_WEFTI_FILE_GENERATE_COUNT") else {
        return Ok(Vec::new());
    };
    let count = index(count).ok_or_else(invalid_record)?;
    let dirs: Vec<_> = model
        .dirs()
        .map(|(id, dir)| (id, to_native(&dir.source_dir), to_native(&dir.binary_dir)))
        .collect();
    let cwd = host.initial_cwd();
    let mut requests = Vec::new();
    let mut request_dirs = Vec::new();
    let indices: Vec<usize> = match subset {
        Some(indices) => {
            if indices.iter().any(|&idx| idx >= count) {
                return Err(invalid_record());
            }
            indices.to_vec()
        }
        None => (0..count).collect(),
    };
    for request in indices {
        let section = format!("_WEFTI_FILE_GENERATE_{request}");
        let number = |key: &str| {
            props
                .get(format!("{section}_{key}").as_bytes())
                .and_then(|value| index(value))
                .ok_or_else(invalid_record)
        };
        let dir = number("DIRECTORY")?;
        let (id, source, binary) = dirs.get(dir).ok_or_else(invalid_record)?;
        let args = (0..number("ARGC")?)
            .map(|arg| {
                props
                    .get(format!("{section}_ARG{arg}").as_bytes())
                    .map(|value| value.as_slice())
                    .ok_or_else(invalid_record)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let [b"OUTPUT", output, input_kind, input, options @ ..] = args.as_slice() else {
            return Err(invalid_record());
        };
        let policy = file_generate_policy(model, *id, request);
        let use_directory = policy == PolicyStatus::New;
        let mut request = FileGenerateRequest {
            input_base: if use_directory { source } else { &cwd },
            output_base: if use_directory { binary } else { &cwd },
            output,
            input: match *input_kind {
                b"INPUT" => FileGenerateInput::File(input),
                b"CONTENT" => FileGenerateInput::Content(input),
                _ => return Err(invalid_record()),
            },
            condition: None,
            target: None,
            permissions: FileGeneratePermissions::Default,
            newline: FileGenerateNewline::Native,
        };
        apply_options(&mut request, options)?;
        if let Some(flag) = unsafe_for_partial
            && (request.target.is_some() || policy == PolicyStatus::Warn)
        {
            flag.set(true);
            return Err(invalid_record());
        }
        if !diagnostics_only && policy == PolicyStatus::Warn {
            if !output.windows(2).any(|part| part == b"$<") {
                warn_relative_path(model, host, *id, "OUTPUT", output);
            }
            if let FileGenerateInput::File(input) = request.input {
                warn_relative_path(model, host, *id, "INPUT", input);
            }
        }
        let cmp0189 = props
            .get(format!("{section}_CMP0189").as_bytes())
            .map(|value| value.as_slice() == b"New");
        request_dirs.push((*id, origin(props, &section), policy, cmp0189));
        requests.push(request);
    }

    let request_dirs: HashMap<_, _> = requests
        .iter()
        .map(std::ptr::from_ref)
        .zip(request_dirs)
        .collect();
    let eval_contexts = file_generate_contexts(model, configs);
    let contexts = eval_contexts
        .iter()
        .map(|context| FileGenerateContext {
            configuration: &context.config.0,
            language: context
                .language
                .as_ref()
                .map(|language| language.as_slice()),
        })
        .collect::<Vec<_>>();
    let mut usage = UsageResolver::new(model);
    if let Some(result) = result {
        usage = usage.with_traced_sources(&result.traced_sources);
    }
    let objects = ObjectPaths::new(result.into_iter().flat_map(|result| &result.targets));
    let root = &model.dir(DirId::ROOT).source_dir;
    let timestamp = |format: Option<&[u8]>, utc| format_timestamp(host, format, utc);
    let mut condition_result: Option<BString> = None;
    let mut request_dir = None;
    let diagnostic_options = RenderOptions {
        relative_base: Some(root.clone()),
        ..RenderOptions::default()
    };
    let mut evaluate = |value: &[u8],
                        request: &FileGenerateRequest<'_>,
                        context: FileGenerateContext<'_>| {
        let (dir, backtrace, policy, cmp0189) = request_dirs
            .get(&std::ptr::from_ref(request))
            .ok_or_else(invalid_record)?;
        request_dir = Some(*dir);
        let mut genex_host = usage
            .host(*dir)
            .with_object_paths(&objects)
            .with_clock(host, &timestamp);
        let error = |message| GenError::Write {
            path: request.output.into(),
            message,
        };
        let target = request
            .target
            .map(|name| {
                genex_host.find_target(name).ok_or_else(|| {
                    error(format!("Unknown target \"{}\".", String::from_utf8_lossy(name)).into())
                })
            })
            .transpose()?;
        let policies: Vec<(&'static [u8], bool)> = cmp0189
            .map(|new| (b"CMP0189".as_slice(), new))
            .into_iter()
            .collect();
        let mut genex_host = CallSitePolicies {
            inner: &mut genex_host,
            policies: &policies,
            host,
            options: &diagnostic_options,
            suppress_warnings: model
                .definition(*dir, b"CMAKE_SUPPRESS_DEVELOPER_WARNINGS")
                .is_some_and(|value| truth::is_on(value)),
            unsafe_for_partial,
        };
        let ctx = EvalContext {
            config: ConfigId(context.configuration.into()),
            language: context.language.map(BString::from),
            current: target,
            head: target,
            site: EvalSite {
                backtrace: backtrace.clone(),
                property: None,
            },
            ..EvalContext::default()
        };
        let evaluate_value = |value: &[u8], host: &mut dyn GenexHost| {
            parse(value)
                .and_then(|ast| evaluate(&ast, &ctx, host))
                .map(|(value, _)| value)
                .map_err(|err| match err {
                    GenexError::Generation { message } => {
                        generation_error(model, *dir, &message.to_string())
                    }
                    _ => expression_error(err, backtrace, root),
                })
        };
        // The shared writer asks for the output name before the condition.
        // Check the condition first and pass its result back to the writer.
        if !std::ptr::eq(value, request.output)
            && let Some(result) = condition_result.take()
        {
            return Ok(result);
        }
        if std::ptr::eq(value, request.output) {
            condition_result = None;
            if let Some(condition) = request.condition {
                let condition_value = evaluate_value(condition, &mut genex_host)?;
                match condition_value.as_slice() {
                    b"0" => {
                        condition_result = Some(condition_value);
                        return Ok(BString::default());
                    }
                    b"1" => condition_result = Some(condition_value),
                    _ => {
                        let message = format!(
                            "Evaluation file condition \"{}\" did not evaluate to valid content. Got \"{condition_value}\".",
                            BString::from(condition),
                        );
                        return Err(generation_error(model, *dir, &message));
                    }
                }
            }
            let output = evaluate_value(value, &mut genex_host)?;
            if !diagnostics_only && *policy == PolicyStatus::Warn {
                warn_relative_path(model, host, *dir, "OUTPUT", &output);
            }
            return Ok(output);
        }
        let content = evaluate_value(value, &mut genex_host)?;
        Ok(terminate_content(request, content))
    };
    if diagnostics_only {
        for request in &requests {
            let input = match request.input {
                FileGenerateInput::Content(input) => input.to_vec(),
                FileGenerateInput::File(input) => {
                    let path = request.input_base.join(to_native(input));
                    let Ok(input) =
                        host.read(&path, wefti_host::ReadRange::All { limit: 16 << 20 })
                    else {
                        continue;
                    };
                    input
                }
            };
            for &context in &contexts {
                let result = evaluate(request.output, request, context).and_then(|output| {
                    if let Some(condition) = request.condition
                        && evaluate(condition, request, context)? != "1"
                    {
                        return Ok(output);
                    }
                    evaluate(&input, request, context)
                });
                if let Err(GenError::Invalid(message)) = result {
                    host.write_out(Stream::Stderr, &message);
                }
            }
        }
        return Ok(Vec::new());
    }
    evaluate_generated_files(&requests, &contexts, evaluate, host)
        .map_err(|error| collision_error(model, request_dir, error))
}

fn expression_error(error: GenexError, backtrace: &Backtrace, root: &[u8]) -> GenError {
    let message = error.at_call_site(backtrace, root).to_string();
    if message.starts_with('\n') {
        GenError::Invalid(message.into())
    } else {
        GenError::Invalid(format!("\n{message}").into())
    }
}

fn terminate_content(request: &FileGenerateRequest<'_>, mut content: BString) -> BString {
    if matches!(request.input, FileGenerateInput::Content(_))
        && !matches!(request.newline, FileGenerateNewline::Native)
        && !content.is_empty()
        && !content.ends_with(b"\n")
    {
        content.push(b'\n');
    }
    content
}

fn listfile(model: &ProjectModel, dir: DirId) -> BString {
    use wefti_base::path_lex::Lexical;

    let source = Lexical::new(&model.dir(dir).source_dir);
    let root = Lexical::new(&model.dir(DirId::ROOT).source_dir);
    let path = source
        .relative(root)
        .unwrap_or_else(|| model.dir(dir).source_dir.clone());
    if path == "." {
        return "CMakeLists.txt".into();
    }
    Lexical::new(&path).append(b"CMakeLists.txt")
}

fn warn_relative_path(model: &ProjectModel, host: &dyn Host, dir: DirId, role: &str, path: &[u8]) {
    if path.is_empty()
        || to_native(path).is_absolute()
        || model
            .definition(dir, b"CMAKE_SUPPRESS_DEVELOPER_WARNINGS")
            .is_some_and(|value| truth::is_on(value))
    {
        return;
    }
    let file = listfile(model, dir);
    let body = format!(
        "Policy CMP0070 is not set: Define file(GENERATE) behavior for relative paths.  Run \"cmake --help-policy CMP0070\" for policy details.  Use the cmake_policy command to set the policy and suppress this warning.\nfile(GENERATE) given relative {role} path:\n  {}\nThis is not defined behavior unless CMP0070 is set to NEW.  For compatibility with older versions of CMake, the previous undefined behavior will be used.",
        BString::from(path)
    );
    let mut body = format_paragraphs(body.as_bytes(), 2, 77);
    while body.ends_with(b"\n") {
        body.pop();
    }
    host.write_out(
        Stream::Stderr,
        format!("CMake Warning (policy) in {file}:\n{body}\nThis warning is for project developers.  Use -Wno-author or -Wno-policy to\nsuppress it.\n\n").as_bytes(),
    );
}

fn generation_error(model: &ProjectModel, dir: DirId, message: &str) -> GenError {
    let file = listfile(model, dir);
    let body = format_paragraphs(message.as_bytes(), 2, 77);
    GenError::Invalid(format!("\nCMake Error in {file}:\n{body}\n\n").into())
}

fn collision_error(model: &ProjectModel, dir: Option<DirId>, error: GenError) -> GenError {
    match error {
        GenError::Write { path, message }
            if message == "more than one file(GENERATE) request uses the same output path" =>
        {
            GenError::Invalid(format!(
                "\nCMake Error: Files to be generated by multiple different commands: \"{path}\"\n\n"
            ).into())
        }
        GenError::Write { path, message }
            if message == "file(GENERATE) produced different content for the same output path"
                && let Some(dir) = dir =>
        {
            generation_error(model, dir, &format!(
                "Evaluation file to be written multiple times with different content. This is generally caused by the content evaluating the configuration type, language, or location of object files:\n {path}"
            ))
        }
        error => error,
    }
}

fn format_timestamp(host: &dyn Host, format: Option<&[u8]>, utc: bool) -> Option<BString> {
    let format = format
        .filter(|format| !format.is_empty())
        .unwrap_or(if utc {
            b"%Y-%m-%dT%H:%M:%SZ"
        } else {
            b"%Y-%m-%dT%H:%M:%S"
        });
    let (secs, nanos) = if let Some(epoch) = host
        .env_get(b"SOURCE_DATE_EPOCH")
        .filter(|epoch| !epoch.is_empty())
    {
        let secs = wefti_base::parse_source_date_epoch(&epoch)?;
        if secs == -1 {
            return Some(BString::default());
        }
        (secs, 0)
    } else {
        host.note_clock_content();
        let now = host.now();
        (now.secs, i32::try_from(now.nanos).ok()?)
    };
    let instant = Timestamp::new(secs, nanos).ok()?;
    let zone = if utc { TimeZone::UTC } else { host.time_zone() };
    let zoned = instant.to_zoned(zone);
    let mut result = BString::default();
    let mut bytes = format.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            result.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b'%') | None => result.push(b'%'),
            Some(b'f') => result.extend_from_slice(format!("{:06}", nanos / 1000).as_bytes()),
            Some(b's') => result.extend_from_slice(secs.to_string().as_bytes()),
            Some(b'Z') if utc => result.extend_from_slice(b"GMT"),
            Some(b'Z') => result.extend_from_slice(
                zoned
                    .time_zone()
                    .to_offset_info(instant)
                    .abbreviation()
                    .as_bytes(),
            ),
            Some(
                spec @ (b'd' | b'H' | b'I' | b'j' | b'm' | b'b' | b'B' | b'M' | b'S' | b'U' | b'V'
                | b'w' | b'a' | b'A' | b'y' | b'Y' | b'z'),
            ) => result.extend_from_slice(strtime::format([b'%', spec], &zoned).ok()?.as_bytes()),
            Some(spec) => result.extend_from_slice(&[b'%', spec]),
        }
    }
    Some(result)
}

fn origin(props: &PropertyMap, section: &str) -> Backtrace {
    let frames: Vec<_> = (0..)
        .map_while(|frame| {
            let key = format!("{section}_FRAME_{frame}");
            let get = |field: &str| props.get(format!("{key}_{field}").as_bytes());
            Some(Frame {
                file: get("FILE")?.as_slice().into(),
                line: u32::try_from(index(get("LINE")?)?).ok()?,
                name: get("NAME").map(|name| name.as_slice().into()),
                kind: if get("DEFERRED").is_some() {
                    FrameKind::Deferred
                } else {
                    FrameKind::Command
                },
            })
        })
        .collect();
    frames
        .into_iter()
        .rev()
        .fold(Backtrace::default(), |trace, frame| trace.push(frame))
}

fn index(value: &[u8]) -> Option<usize> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn invalid_record() -> GenError {
    GenError::Write {
        path: "file(GENERATE)".into(),
        message: "Invalid file generation request.".into(),
    }
}

fn apply_options<'a>(
    request: &mut FileGenerateRequest<'a>,
    options: &[&'a [u8]],
) -> Result<(), GenError> {
    let mut options = options.iter().copied().peekable();
    while let Some(option) = options.next() {
        match option {
            b"CONDITION" => request.condition = Some(options.next().ok_or_else(invalid_record)?),
            b"TARGET" => request.target = Some(options.next().ok_or_else(invalid_record)?),
            b"NEWLINE_STYLE" => {
                request.newline = match options.next() {
                    Some(b"LF" | b"UNIX") => FileGenerateNewline::Lf,
                    Some(b"CRLF" | b"DOS" | b"WIN32") => FileGenerateNewline::CrLf,
                    _ => return Err(invalid_record()),
                };
            }
            b"NO_SOURCE_PERMISSIONS" => request.permissions = FileGeneratePermissions::NoSource,
            b"USE_SOURCE_PERMISSIONS" => request.permissions = FileGeneratePermissions::Default,
            b"FILE_PERMISSIONS" => {
                let mut mode = 0;
                while let Some(bits) = options.peek().and_then(|value| permission(value)) {
                    mode |= bits;
                    options.next();
                }
                request.permissions = FileGeneratePermissions::Explicit(mode);
            }
            _ => return Err(invalid_record()),
        }
    }
    Ok(())
}

fn permission(value: &[u8]) -> Option<u32> {
    Some(match value {
        b"SETUID" => 0o4000,
        b"SETGID" => 0o2000,
        b"OWNER_READ" => 0o400,
        b"OWNER_WRITE" => 0o200,
        b"OWNER_EXECUTE" => 0o100,
        b"GROUP_READ" => 0o040,
        b"GROUP_WRITE" => 0o020,
        b"GROUP_EXECUTE" => 0o010,
        b"WORLD_READ" => 0o004,
        b"WORLD_WRITE" => 0o002,
        b"WORLD_EXECUTE" => 0o001,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn explicit_newlines_terminate_nonempty_generated_content_once() {
        let work = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let mut request = FileGenerateRequest {
            output: b"file",
            input: FileGenerateInput::Content(b"$<1:value>"),
            input_base: work,
            output_base: work,
            condition: None,
            target: None,
            permissions: FileGeneratePermissions::Default,
            newline: FileGenerateNewline::CrLf,
        };
        assert_eq!(terminate_content(&request, "value".into()), "value\n");
        assert_eq!(terminate_content(&request, "value\n".into()), "value\n");
        assert!(terminate_content(&request, BString::default()).is_empty());
        request.newline = FileGenerateNewline::Native;
        assert_eq!(terminate_content(&request, "value".into()), "value");
    }

    #[test]
    fn cycle_error_uses_single_blank_lines_around_output_path() {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/work/src".into(), "/work/build".into());
        let err = generation_error(
            &model,
            DirId::ROOT,
            "Evaluation output file\n  \"/work/build/out.cpp\"\ndepends on the sources of a target it is used in.  This is a dependency loop and is not allowed.",
        );
        let GenError::Invalid(text) = err else {
            panic!("expected invalid generation error");
        };
        let text = text.to_string();
        assert!(
            text.contains(
                "CMake Error in CMakeLists.txt:\n  Evaluation output file\n\n    \"/work/build/out.cpp\"\n\n  depends on the sources"
            ),
            "{text}"
        );
        assert!(
            !text.contains("\n\n\n    \"/work/build/out.cpp\""),
            "{text}"
        );
    }
}
