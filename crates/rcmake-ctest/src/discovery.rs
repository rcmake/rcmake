use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcmake_base::{BString, Limits, list};
use rcmake_eval::{
    CmdError, CmdFlags, CmdResult, Cx, Flow, IncludeOptions, Interp, InterpConfig, LogLevel,
    Registry, RunMode,
};
use rcmake_expr::ExpandedArg;
use rcmake_host::path::{from_native, to_native};
use rcmake_host::{CommandSpec, Follow, Host};

use crate::CtestError;

const MAX_RECURSION: u32 = 128;
const TEST_FILE: &str = "CTestTestfile.cmake";
const SCRIPTABLE: CmdFlags = CmdFlags { scriptable: true };

pub(crate) struct Test {
    pub(crate) name: BString,
    pub(crate) command: CommandSpec,
    pub(crate) directory: PathBuf,
    pub(crate) properties: BTreeMap<BString, BString>,
    pub(crate) timeout: crate::timeout::Settings,
}

impl Test {
    pub(crate) fn property(&self, key: &[u8]) -> &[u8] {
        self.properties
            .get(key)
            .map_or(b"", |value| value.as_slice())
    }

    pub(crate) fn list(&self, key: &[u8]) -> Vec<BString> {
        list::split(self.property(key), list::Empty::Drop)
    }

    pub(crate) fn working_directory(&self) -> PathBuf {
        let directory = self.property(b"WORKING_DIRECTORY");
        if directory.is_empty() {
            self.directory.clone()
        } else {
            self.directory.join(to_native(directory))
        }
    }
}

#[derive(Default)]
struct Discovery {
    tests: Vec<Test>,
    names: BTreeMap<BString, Vec<usize>>,
}

thread_local! {
    // Interpreter command callbacks are function pointers. Keep one collector
    // per discovery call on the current thread.
    static COLLECTOR: RefCell<Discovery> = RefCell::new(Discovery::default());
}

struct DiscoveryScope(Discovery);

impl DiscoveryScope {
    fn enter() -> Self {
        Self(COLLECTOR.take())
    }
}

impl Drop for DiscoveryScope {
    fn drop(&mut self) {
        COLLECTOR.replace(std::mem::take(&mut self.0));
    }
}

#[cfg(test)]
pub(crate) fn load(
    host: Arc<dyn Host>,
    dir: &Path,
    config: Option<&BString>,
) -> Result<Vec<Test>, CtestError> {
    load_with_settings(host, dir, config).map(|(tests, _)| tests)
}

/// Loads the tests and the resource settings of the top-level test file.
pub(crate) fn load_with_settings(
    host: Arc<dyn Host>,
    dir: &Path,
    config: Option<&BString>,
) -> Result<(Vec<Test>, crate::resources::TestfileSettings), CtestError> {
    let path = dir.join(TEST_FILE);
    match host.metadata(&path, Follow::Yes) {
        Ok(_) => {}
        Err(error) if error.kind == ErrorKind::NotFound => return Ok(Default::default()),
        Err(source) => return Err(CtestError::Access { path, source }),
    }
    let mut interp = interpreter(host, dir, register);
    interp.cx().set_var(
        b"CTEST_CONFIGURATION_TYPE",
        config.cloned().unwrap_or_default(),
    );
    let _scope = DiscoveryScope::enter();
    if interp.run_embedded_script(&path).exit_code != 0 {
        return Err(CtestError::Load(path));
    }
    let mut cx = interp.cx();
    let settings = crate::resources::TestfileSettings {
        spec_file: cx.var(b"CTEST_RESOURCE_SPEC_FILE"),
        error_action: cx.var(b"CTEST_RESOURCE_ERROR_ACTION"),
    };
    Ok((COLLECTOR.take().tests, settings))
}

fn interpreter(host: Arc<dyn Host>, dir: &Path, commands: fn(&mut Registry)) -> Interp {
    let cmake_command = crate::script::cmake_executable(host.as_ref());
    let (_, cmake_root) = rcmake_host::discover_cmake_root(host.as_ref(), None);
    let mut interp = Interp::new(
        InterpConfig {
            services: Default::default(),
            host,
            mode: RunMode::Script,
            cmake_root: cmake_root.unwrap_or_default(),
            cmake_command,
            cwd: dir.to_path_buf(),
            limits: Limits {
                max_recursion: MAX_RECURSION,
                ..Limits::default()
            },
            diag: rcmake_diag::DiagOptions::default(),
            defines: Vec::new(),
            script_args: Vec::new(),
        },
        commands,
    );
    interp.set_log_level(Some(LogLevel::Notice));
    interp
}

#[derive(Default)]
pub(crate) struct CustomCommands {
    pub(crate) before: Vec<CommandSpec>,
    pub(crate) after: Vec<CommandSpec>,
    /// The memory check commands and ignore list.
    pub(crate) memcheck: crate::memcheck::Custom,
}

pub(crate) fn custom_commands(
    host: Arc<dyn Host>,
    dir: &Path,
) -> Result<CustomCommands, CtestError> {
    let path = dir.join("CTestCustom.cmake");
    match host.metadata(&path, Follow::Yes) {
        Ok(_) => {}
        Err(error) if error.kind == ErrorKind::NotFound => return Ok(CustomCommands::default()),
        Err(source) => return Err(CtestError::Access { path, source }),
    }
    let mut interp = interpreter(host, dir, rcmake_commands::register_all);
    if interp.run_script(&path).exit_code != 0 {
        return Err(CtestError::Load(path));
    }
    let mut cx = interp.cx();
    let mut read = |key: &[u8]| {
        let value = cx.var_or_empty(key);
        split_commands(&mut cx, &value).ok_or_else(|| CtestError::Load(path.clone()))
    };
    let commands =
        |pairs: Vec<(BString, CommandSpec)>| pairs.into_iter().map(|(_, spec)| spec).collect();
    let before = commands(read(b"CTEST_CUSTOM_PRE_TEST")?);
    let after = commands(read(b"CTEST_CUSTOM_POST_TEST")?);
    let memcheck = crate::memcheck::Custom {
        pre: read(b"CTEST_CUSTOM_PRE_MEMCHECK")?,
        post: read(b"CTEST_CUSTOM_POST_MEMCHECK")?,
        ignore: list::split(
            &cx.var_or_empty(b"CTEST_CUSTOM_MEMCHECK_IGNORE"),
            list::Empty::Drop,
        ),
    };
    Ok(CustomCommands {
        before,
        after,
        memcheck,
    })
}

/// Splits each command of the CMake list `value` into a program and arguments.
///
/// Returns each command text with its split form, or `None` for a command
/// that does not split or has no program.
pub(crate) fn split_commands(cx: &mut Cx<'_>, value: &[u8]) -> Option<Vec<(BString, CommandSpec)>> {
    list::split(value, list::Empty::Drop)
        .into_iter()
        .map(|raw| {
            let words = crate::script::split_command(cx, &raw).ok()?;
            let mut words = words.into_iter();
            let program = words.next().filter(|word| !word.is_empty())?;
            Some((
                raw,
                CommandSpec {
                    program,
                    args: words.collect(),
                },
            ))
        })
        .collect()
}

fn register(registry: &mut Registry) {
    rcmake_commands::register_all(registry);
    registry.add("add_test", add_test, SCRIPTABLE);
    registry.add("set_tests_properties", set_properties, SCRIPTABLE);
    registry.add(
        "set_directory_properties",
        set_directory_properties,
        SCRIPTABLE,
    );
    registry.add("subdirs", subdirs, SCRIPTABLE);
    registry.add("add_subdirectory", add_subdirectory, SCRIPTABLE);
    registry.add("discover_tests", crate::discover::run, SCRIPTABLE);
}

fn add_test(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name, program, args @ ..] = args else {
        return Err(CmdError::Status("requires a test name and command".into()));
    };
    let test = Test {
        name: name.value.clone(),
        command: CommandSpec {
            program: program.value.clone(),
            args: args.iter().map(|arg| arg.value.clone()).collect(),
        },
        directory: cx.current_binary_dir(),
        properties: BTreeMap::new(),
        timeout: Default::default(),
    };
    register_test(test);
    Ok(Flow::Normal)
}

pub(crate) fn register_test(test: Test) {
    COLLECTOR.with_borrow_mut(|state| {
        state
            .names
            .entry(test.name.clone())
            .or_default()
            .push(state.tests.len());
        state.tests.push(test);
    });
}

fn set_properties(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let Some(keyword) = args.iter().position(|arg| arg.value == "PROPERTIES") else {
        return Err(CmdError::Status("requires the PROPERTIES keyword".into()));
    };
    let (names, tail) = args.split_at(keyword);
    let (pairs, remainder) = tail.get(1..).unwrap_or_default().as_chunks::<2>();
    if names.is_empty() || !remainder.is_empty() {
        return Err(CmdError::Status(
            "requires test names and property-value pairs".into(),
        ));
    }
    let directory = cx.current_binary_dir();
    COLLECTOR.with_borrow_mut(|state| {
        for name in names {
            if let Some(ids) = state.names.get(&name.value) {
                for &id in ids {
                    if let Some(test) = state
                        .tests
                        .get_mut(id)
                        .filter(|test| test.directory == directory)
                    {
                        for [key, value] in pairs {
                            test.timeout.apply(&key.value, &value.value);
                            if key.value == "TIMEOUT_AFTER_MATCH" {
                                let args = list::split(&value.value, list::Empty::Drop);
                                let [delay, pattern] = args.as_slice() else {
                                    let message = format!(
                                        "TIMEOUT_AFTER_MATCH expects two arguments, found {}\n",
                                        args.len()
                                    );
                                    cx.host()
                                        .write_out(rcmake_host::Stream::Stderr, message.as_bytes());
                                    continue;
                                };
                                if let Err(error) = test.timeout.set_after_match(delay, pattern) {
                                    let message = format!(
                                        "{error}\nRegularExpression::compile(): Error in compile.\n"
                                    );
                                    cx.host()
                                        .write_out(rcmake_host::Stream::Stdout, message.as_bytes());
                                }
                            }
                            if matches!(
                                key.value.as_slice(),
                                b"REQUIRED_FILES"
                                    | b"LABELS"
                                    | b"ENVIRONMENT"
                                    | b"ENVIRONMENT_MODIFICATION"
                                    | b"RESOURCE_LOCK"
                                    | b"FIXTURES_SETUP"
                                    | b"FIXTURES_REQUIRED"
                                    | b"FIXTURES_CLEANUP"
                                    | b"DEPENDS"
                                    | b"PASS_REGULAR_EXPRESSION"
                                    | b"FAIL_REGULAR_EXPRESSION"
                                    | b"SKIP_REGULAR_EXPRESSION"
                            ) {
                                let property =
                                    test.properties.entry(key.value.clone()).or_default();
                                append_property(property, &value.value);
                            } else {
                                test.properties
                                    .insert(key.value.clone(), value.value.clone());
                            }
                        }
                    }
                }
            }
        }
    });
    Ok(Flow::Normal)
}

fn append_property(property: &mut BString, value: &[u8]) {
    if !property.is_empty() && !value.is_empty() {
        property.push(b';');
    }
    property.extend_from_slice(value);
}

fn set_directory_properties(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [keyword, properties @ ..] = args else {
        return Ok(Flow::Normal);
    };
    let (pairs, _) = properties.as_chunks::<2>();
    if keyword.value != "PROPERTIES" {
        return Ok(Flow::Normal);
    }
    let directory = cx.current_binary_dir();
    COLLECTOR.with_borrow_mut(|state| {
        for test in state
            .tests
            .iter_mut()
            .filter(|test| test.directory == directory)
        {
            for [key, value] in pairs.iter().filter(|[key, _]| key.value == "LABELS") {
                append_property(
                    test.properties.entry(key.value.clone()).or_default(),
                    &value.value,
                );
            }
        }
    });
    Ok(Flow::Normal)
}

fn add_subdirectory(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    match args {
        [directory, ..] => subdirs(cx, std::slice::from_ref(directory)),
        [] => Err(CmdError::Status("requires a directory".into())),
    }
}

fn subdirs(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if args.is_empty() {
        return Err(CmdError::Status(
            "called with incorrect number of arguments".into(),
        ));
    }
    if cx
        .backtrace()
        .frames()
        .nth(MAX_RECURSION as usize)
        .is_some()
    {
        return Err(CmdError::Status(
            "exceeded the test directory recursion limit".into(),
        ));
    }
    let parent = cx.current_binary_dir();
    let parent_bytes = from_native(&parent);
    for arg in args {
        let dir = parent.join(to_native(&arg.value));
        let file = dir.join(TEST_FILE);
        match cx.host().metadata(&file, Follow::Yes) {
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(CmdError::Status(
                    format!("cannot access {}: {error}", file.display()).into(),
                ));
            }
        }
        let dir_bytes = from_native(&dir);
        cx.project().set_root_dirs(dir_bytes.clone(), dir_bytes);
        let result = cx.include_file(&file, IncludeOptions::default());
        cx.project()
            .set_root_dirs(parent_bytes.clone(), parent_bytes.clone());
        result?;
    }
    Ok(Flow::Normal)
}
