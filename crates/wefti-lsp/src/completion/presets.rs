//! Completion for `CMakePresets.json` and `CMakeUserPresets.json`.
//!
//! The user edits these files, so the text is often not valid JSON. The scanner
//! accepts incomplete text and records the containers around the cursor.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use wefti_host::{FileKind, Follow, Host, ReadRange, path::to_native};
use wefti_json::{ReadOptions, Value, parse, write_compact};
use wefti_language_tools::discovery::normalize_lexical;

use crate::{
    features,
    json::{object, uint},
    position::{Lines, PositionEncoding},
    uri,
};

const PROJECT_FILE: &str = "CMakePresets.json";
const USER_FILE: &str = "CMakeUserPresets.json";
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_FILES: usize = 64;
const MAX_DEPTH: usize = 64;
const MAX_CONTAINERS: usize = 20_000;
const MAX_STRINGS: usize = 100_000;
const ITEM: &str = "[]";

/// Return whether a URI names a presets file.
pub(crate) fn is_presets_uri(uri: &str) -> bool {
    uri.rsplit('/')
        .next()
        .is_some_and(|name| name == PROJECT_FILE || name == USER_FILE)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Key,
    Colon,
    Value,
    Comma,
}

#[derive(Clone)]
struct Frame {
    container: usize,
    object: bool,
    expect: Expect,
    key: Option<String>,
}

#[derive(Default)]
struct Container {
    parent: Option<usize>,
    /// Key of this container in its parent object.
    key: Option<String>,
    keys: Vec<String>,
    /// Scalar values. The key is `None` for an array item.
    values: Vec<(Option<String>, String)>,
}

impl Container {
    fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(name, _)| name.as_deref() == Some(key))
            .map(|(_, value)| value.as_str())
    }
}

enum Token {
    /// The cursor is between tokens.
    Gap,
    /// The cursor is on a word that has no quotes.
    Word(Range<usize>),
    /// The cursor is in a string. The range covers the text between the quotes.
    String { content: Range<usize>, closed: bool },
}

struct Cursor {
    stack: Vec<Frame>,
    token: Token,
    /// A colon follows the token at the cursor.
    colon_follows: bool,
    /// A line break separates the cursor from the previous token.
    new_line: bool,
}

#[derive(Default)]
struct Scan {
    containers: Vec<Container>,
    cursor: Option<Cursor>,
}

fn next_is_colon(text: &str, from: usize) -> bool {
    text.get(from..)
        .is_some_and(|tail| tail.trim_ascii_start().starts_with(':'))
}

/// Get the end of the string content and whether a quote closes the string.
fn string_end(bytes: &[u8], start: usize) -> (usize, bool) {
    let mut at = start;
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'"' => return (at, true),
            b'\n' | b'\r' => return (at, false),
            b'\\' if bytes.get(at + 1).is_some_and(|&next| next >= b' ') => at += 2,
            _ => at += 1,
        }
    }
    (bytes.len(), false)
}

fn decode_string(token: &[u8]) -> Option<String> {
    parse(token, &ReadOptions::default())
        .ok()?
        .as_str()
        .map(str::to_owned)
}

impl Scan {
    /// Read the document. Pass the cursor offset to record its position.
    fn new(text: &str, offset: Option<usize>) -> Self {
        let mut scan = Self::default();
        if text.len() > MAX_TEXT_BYTES {
            return scan;
        }
        let bytes = text.as_bytes();
        let mut stack: Vec<Frame> = Vec::new();
        let mut at = if text.starts_with('\u{feff}') { 3 } else { 0 };
        let mut previous_end = at;
        let mut strings = 0;
        while let Some(&byte) = bytes.get(at) {
            if byte.is_ascii_whitespace() {
                at += 1;
                continue;
            }
            let new_line = |offset: usize| {
                text.get(previous_end..offset)
                    .is_some_and(|gap| gap.contains('\n'))
            };
            if scan.cursor.is_none()
                && let Some(offset) = offset
                && at >= offset
            {
                scan.cursor = Some(Cursor {
                    stack: stack.clone(),
                    token: Token::Gap,
                    colon_follows: byte == b':',
                    new_line: new_line(offset),
                });
            }
            match byte {
                b'"' => {
                    let start = at + 1;
                    let (end, closed) = string_end(bytes, start);
                    let after = end + usize::from(closed);
                    let colon = next_is_colon(text, after);
                    let at_cursor = scan.cursor.is_none()
                        && offset.is_some_and(|offset| offset > at && offset <= end);
                    if at_cursor {
                        scan.cursor = Some(Cursor {
                            stack: stack.clone(),
                            token: Token::String {
                                content: start..end,
                                closed,
                            },
                            colon_follows: colon,
                            new_line: false,
                        });
                    }
                    strings += 1;
                    if strings > MAX_STRINGS {
                        break;
                    }
                    // The string under the cursor is not part of the document yet.
                    let value = if closed && !at_cursor {
                        bytes.get(at..after).and_then(decode_string)
                    } else {
                        None
                    };
                    scan.scalar(&mut stack, value, colon);
                    at = after;
                }
                b'{' | b'[' => {
                    if stack.len() >= MAX_DEPTH || scan.containers.len() >= MAX_CONTAINERS {
                        break;
                    }
                    let object = byte == b'{';
                    let parent = stack.last().map(|frame| frame.container);
                    let key = stack.last_mut().and_then(|frame| {
                        frame.expect = Expect::Comma;
                        frame.object.then(|| frame.key.clone()).flatten()
                    });
                    stack.push(Frame {
                        container: scan.containers.len(),
                        object,
                        expect: if object { Expect::Key } else { Expect::Value },
                        key: None,
                    });
                    scan.containers.push(Container {
                        parent,
                        key,
                        ..Container::default()
                    });
                    at += 1;
                }
                b'}' | b']' => {
                    let object = byte == b'}';
                    if let Some(index) = stack.iter().rposition(|frame| frame.object == object) {
                        stack.truncate(index);
                    }
                    at += 1;
                }
                b':' | b',' => {
                    if let Some(frame) = stack.last_mut() {
                        if byte == b':' {
                            frame.expect = Expect::Value;
                        } else if frame.object {
                            frame.expect = Expect::Key;
                            frame.key = None;
                        } else {
                            frame.expect = Expect::Value;
                        }
                    }
                    at += 1;
                }
                _ => {
                    let length = bytes
                        .get(at..)
                        .unwrap_or_default()
                        .iter()
                        .take_while(|&&byte| {
                            !byte.is_ascii_whitespace() && !b"{}[]:,\"".contains(&byte)
                        })
                        .count();
                    let end = at + length;
                    let at_cursor = scan.cursor.is_none()
                        && offset.is_some_and(|offset| offset > at && offset <= end);
                    if at_cursor {
                        scan.cursor = Some(Cursor {
                            stack: stack.clone(),
                            token: Token::Word(at..end),
                            colon_follows: next_is_colon(text, end),
                            new_line: new_line(at),
                        });
                    }
                    let value = (!at_cursor)
                        .then(|| text.get(at..end).map(str::to_owned))
                        .flatten();
                    scan.scalar(&mut stack, value, next_is_colon(text, end));
                    at = end;
                }
            }
            previous_end = at;
        }
        if scan.cursor.is_none()
            && let Some(offset) = offset
        {
            scan.cursor = Some(Cursor {
                new_line: text
                    .get(previous_end..offset)
                    .is_some_and(|gap| gap.contains('\n')),
                stack,
                token: Token::Gap,
                colon_follows: false,
            });
        }
        scan
    }

    /// Record a string or a word. A `None` value moves the state and stores nothing.
    fn scalar(&mut self, stack: &mut [Frame], value: Option<String>, colon_follows: bool) {
        let Some(frame) = stack.last_mut() else {
            return;
        };
        let Some(container) = self.containers.get_mut(frame.container) else {
            return;
        };
        // A key follows a missing comma or a missing value.
        if frame.object && (colon_follows || !matches!(frame.expect, Expect::Value | Expect::Colon))
        {
            container.keys.extend(value.clone());
            frame.key = value;
            frame.expect = Expect::Colon;
            return;
        }
        if let Some(value) = value {
            let key = frame.object.then(|| frame.key.clone()).flatten();
            container.values.push((key, value));
        }
        frame.expect = Expect::Comma;
    }

    /// Get the keys that lead from the root to a container.
    fn path(&self, stack: &[Frame]) -> Vec<&str> {
        stack
            .iter()
            .skip(1)
            .map(|frame| {
                self.containers
                    .get(frame.container)
                    .and_then(|container| container.key.as_deref())
                    .unwrap_or(ITEM)
            })
            .collect()
    }

    /// Iterate over the containers whose parent is the array `key` of the root object.
    fn presets<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a Container> {
        self.containers.iter().filter(move |container| {
            container
                .parent
                .and_then(|parent| self.containers.get(parent))
                .is_some_and(|array| array.parent == Some(0) && array.key.as_deref() == Some(key))
        })
    }

    fn includes(&self) -> impl Iterator<Item = &str> {
        self.containers
            .iter()
            .filter(|container| {
                container.parent == Some(0) && container.key.as_deref() == Some("include")
            })
            .flat_map(|container| &container.values)
            .map(|(_, value)| value.as_str())
    }
}

const TOP_KEYS: &[&str] = &[
    "version",
    "cmakeMinimumRequired",
    "include",
    "configurePresets",
    "buildPresets",
    "testPresets",
    "packagePresets",
    "workflowPresets",
    "vendor",
    "$schema",
    "$comment",
];
const COMMON_KEYS: &[&str] = &[
    "name",
    "displayName",
    "description",
    "hidden",
    "inherits",
    "condition",
    "environment",
    "vendor",
    "$comment",
];
const CONFIGURE_KEYS: &[&str] = &[
    "generator",
    "architecture",
    "toolset",
    "toolchainFile",
    "graphviz",
    "binaryDir",
    "installDir",
    "cmakeExecutable",
    "cacheVariables",
    "warnings",
    "errors",
    "debug",
    "trace",
];
const BUILD_KEYS: &[&str] = &[
    "configurePreset",
    "inheritConfigureEnvironment",
    "jobs",
    "targets",
    "configuration",
    "cleanFirst",
    "resolvePackageReferences",
    "verbose",
    "nativeToolOptions",
];
const TEST_KEYS: &[&str] = &[
    "configurePreset",
    "inheritConfigureEnvironment",
    "configuration",
    "overwriteConfigurationFile",
    "output",
    "filter",
    "execution",
];
const PACKAGE_KEYS: &[&str] = &[
    "configurePreset",
    "inheritConfigureEnvironment",
    "generators",
    "configurations",
    "variables",
    "configFile",
    "output",
    "packageName",
    "packageVersion",
    "packageDirectory",
    "vendorName",
];
const WORKFLOW_KEYS: &[&str] = &[
    "name",
    "displayName",
    "description",
    "steps",
    "vendor",
    "$comment",
];

/// Diagnostic option keys with the first and last presets version that accepts each one.
const DIAGNOSTIC_KEYS: &[(&str, i64, i64)] = &[
    ("author", 12, i64::MAX),
    ("dev", 1, 11),
    ("deprecated", 1, i64::MAX),
    ("experimental", 12, i64::MAX),
    ("installAbsoluteDestination", 12, i64::MAX),
    ("nonTargetDirective", 13, i64::MAX),
    ("policy", 12, i64::MAX),
    ("strict", 13, i64::MAX),
    ("uninitialized", 1, i64::MAX),
    ("unusedCli", 1, i64::MAX),
];

fn condition_keys(kind: Option<&str>) -> &'static [&'static str] {
    match kind {
        Some("const") => &["type", "value", "$comment"],
        Some("equals" | "notEquals") => &["type", "lhs", "rhs", "$comment"],
        Some("inList" | "notInList") => &["type", "string", "list", "$comment"],
        Some("matches" | "notMatches") => &["type", "string", "regex", "$comment"],
        Some("anyOf" | "allOf") => &["type", "conditions", "$comment"],
        Some("not") => &["type", "condition", "$comment"],
        _ => &[
            "type",
            "value",
            "lhs",
            "rhs",
            "string",
            "list",
            "regex",
            "conditions",
            "condition",
            "$comment",
        ],
    }
}

/// Get the keys that the object at `path` accepts, from the presets schema.
fn object_keys(path: &[&str], object: &Container, version: i64) -> Vec<&'static str> {
    let fixed: &[&str] = match path {
        [] => TOP_KEYS,
        ["cmakeMinimumRequired"] => &["major", "minor", "patch", "$comment"],
        ["workflowPresets", ITEM] => WORKFLOW_KEYS,
        ["workflowPresets", ITEM, "steps", ITEM] => &["type", "name", "$comment"],
        [section, ITEM] => {
            let specific = match *section {
                "configurePresets" => CONFIGURE_KEYS,
                "buildPresets" => BUILD_KEYS,
                "testPresets" => TEST_KEYS,
                "packagePresets" => PACKAGE_KEYS,
                _ => return Vec::new(),
            };
            return COMMON_KEYS.iter().chain(specific).copied().collect();
        }
        [_, ITEM, .., "condition"] | [_, ITEM, "condition", .., "conditions", ITEM] => {
            condition_keys(object.value("type"))
        }
        ["configurePresets", ITEM, "architecture" | "toolset"] => {
            &["value", "strategy", "$comment"]
        }
        ["configurePresets", ITEM, "cacheVariables", _] => &["type", "value"],
        ["configurePresets", ITEM, "debug"] => &["output", "tryCompile", "find", "$comment"],
        ["configurePresets", ITEM, "trace"] => {
            &["mode", "format", "source", "redirect", "$comment"]
        }
        ["configurePresets", ITEM, block @ ("warnings" | "errors")] => {
            let mut keys: Vec<_> = DIAGNOSTIC_KEYS
                .iter()
                .filter(|(_, first, last)| (*first..=*last).contains(&version))
                .map(|(key, _, _)| *key)
                .collect();
            if *block == "warnings" {
                keys.push("systemVars");
            }
            keys.push("$comment");
            return keys;
        }
        ["testPresets", ITEM, "output"] => &[
            "shortProgress",
            "verbosity",
            "debug",
            "outputOnFailure",
            "quiet",
            "outputLogFile",
            "outputJUnitFile",
            "labelSummary",
            "subprojectSummary",
            "maxPassedTestOutputSize",
            "maxFailedTestOutputSize",
            "testOutputTruncation",
            "maxTestNameWidth",
            "$comment",
        ],
        ["testPresets", ITEM, "filter"] => &["include", "exclude", "$comment"],
        ["testPresets", ITEM, "filter", "include"] => {
            &["name", "label", "useUnion", "index", "$comment"]
        }
        ["testPresets", ITEM, "filter", "include", "index"] => {
            &["start", "end", "stride", "specificTests", "$comment"]
        }
        ["testPresets", ITEM, "filter", "exclude"] => &["name", "label", "fixtures", "$comment"],
        ["testPresets", ITEM, "filter", "exclude", "fixtures"] => {
            &["any", "setup", "cleanup", "$comment"]
        }
        ["testPresets", ITEM, "execution"] => &[
            "stopOnFailure",
            "enableFailover",
            "jobs",
            "resourceSpecFile",
            "testLoad",
            "showOnly",
            "repeat",
            "interactiveDebugging",
            "scheduleRandom",
            "timeout",
            "noTestsAction",
            "testPassthroughArguments",
            "$comment",
        ],
        ["testPresets", ITEM, "execution", "repeat"] => &["mode", "count", "$comment"],
        ["packagePresets", ITEM, "output"] => &["debug", "verbose", "$comment"],
        // `environment`, `cacheVariables`, `variables`, and `vendor` have free keys.
        _ => &[],
    };
    fixed.to_vec()
}

const MACROS: &[(&str, &str)] = &[
    ("${sourceDir}", "Project source directory"),
    ("${sourceParentDir}", "Parent of the source directory"),
    ("${sourceDirName}", "Name of the source directory"),
    ("${presetName}", "Name of this preset"),
    ("${generator}", "Generator of this preset"),
    ("${hostSystemName}", "Name of the host system"),
    ("${fileDir}", "Directory of this presets file"),
    ("${dollar}", "A dollar sign"),
    ("${pathListSep}", "Path list separator of the host"),
    ("$env{", "Environment variable of the preset"),
    ("$penv{", "Environment variable of the parent process"),
    ("$vendor{", "Macro of a vendor"),
];

/// Get the byte range of a macro that the user is typing before the cursor.
fn open_macro(content: &str) -> Option<usize> {
    let start = content.rfind('$')?;
    let tail = content.get(start + 1..)?;
    let (namespace, name) = tail.split_once('{').unwrap_or((tail, ""));
    (namespace.bytes().all(|byte| byte.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(start)
}

fn expand_include(
    include: &str,
    source_dir: &Path,
    file_dir: &Path,
    host: &dyn Host,
) -> Option<PathBuf> {
    let text = |path: &Path| path.to_str().map(str::to_owned);
    let mut result = String::new();
    let mut rest = include;
    while let Some(start) = rest.find('$') {
        result.push_str(rest.get(..start)?);
        let (namespace, tail) = rest.get(start + 1..)?.split_once('{')?;
        let (name, tail) = tail.split_once('}')?;
        match (namespace, name) {
            ("", "sourceDir") => result.push_str(&text(source_dir)?),
            ("", "sourceParentDir") => result.push_str(&text(source_dir.parent()?)?),
            ("", "sourceDirName") => result.push_str(source_dir.file_name()?.to_str()?),
            ("", "fileDir") => result.push_str(&text(file_dir)?),
            ("", "dollar") => result.push('$'),
            ("penv", _) => {
                let value = host.env_get(name.as_bytes()).unwrap_or_default();
                result.push_str(std::str::from_utf8(&value).ok()?);
            }
            _ => return None,
        }
        if result.len() > 4096 {
            return None;
        }
        rest = tail;
    }
    result.push_str(rest);
    let path = to_native(result.as_bytes());
    Some(normalize_lexical(&if path.has_root() {
        path
    } else {
        file_dir.join(path)
    }))
}

/// Collect the name and description of each preset of a section that the file can see.
///
/// A file sees its own presets and the presets of its includes.
/// `CMakeUserPresets.json` also sees the presets of `CMakePresets.json`.
fn preset_names(
    files: &Files<'_>,
    path: Option<&Path>,
    current: &Scan,
    section: &str,
) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let add = |names: &mut BTreeMap<String, String>, scan: &Scan, file: &str| {
        for preset in scan.presets(section) {
            let Some(name) = preset.value("name").filter(|name| !name.is_empty()) else {
                continue;
            };
            let detail = preset
                .value("displayName")
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if preset.value("hidden") == Some("true") {
                        format!("Hidden preset in {file}")
                    } else {
                        format!("Preset in {file}")
                    }
                });
            names.entry(name.to_owned()).or_insert(detail);
        }
    };
    let file_name = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    add(
        &mut names,
        current,
        &path.map(file_name).unwrap_or_default(),
    );
    let Some((path, source_dir)) = path.and_then(|path| Some((path, path.parent()?))) else {
        return names;
    };
    let mut visited = BTreeSet::from([normalize_lexical(path)]);
    let mut queue = VecDeque::new();
    let follow = |queue: &mut VecDeque<PathBuf>, scan: &Scan, from: &Path| {
        let Some(dir) = from.parent() else {
            return;
        };
        queue.extend(
            scan.includes()
                .take(MAX_FILES)
                .filter_map(|include| expand_include(include, source_dir, dir, files.host)),
        );
    };
    follow(&mut queue, current, path);
    if path.file_name().is_some_and(|name| name == USER_FILE) {
        queue.push_back(source_dir.join(PROJECT_FILE));
    }
    while let Some(next) = queue.pop_front() {
        if visited.len() >= MAX_FILES || !visited.insert(next.clone()) {
            continue;
        }
        let Some(text) = files.read(&next) else {
            continue;
        };
        let scan = Scan::new(&text, None);
        add(&mut names, &scan, &file_name(&next));
        follow(&mut queue, &scan, &next);
    }
    names
}

/// Open editor buffers and the host files behind them.
pub(crate) struct Files<'a> {
    /// Host for files that are not open.
    pub(crate) host: &'a dyn Host,
    /// Text of the open documents, keyed by normalized path.
    pub(crate) open: &'a BTreeMap<PathBuf, Arc<[u8]>>,
}

impl Files<'_> {
    fn read(&self, path: &Path) -> Option<String> {
        if let Some(bytes) = self.open.get(path) {
            return String::from_utf8(bytes.to_vec()).ok();
        }
        let meta = self.host.metadata(path, Follow::Yes).ok()?;
        if meta.kind != FileKind::File || meta.len > MAX_TEXT_BYTES as u64 {
            return None;
        }
        let limit = MAX_TEXT_BYTES as u64;
        String::from_utf8(self.host.read(path, ReadRange::All { limit }).ok()?).ok()
    }
}

struct Items<'a> {
    text: &'a str,
    lines: &'a Lines,
    encoding: PositionEncoding,
    values: Vec<Value>,
}

impl Items<'_> {
    fn push(
        &mut self,
        label: &str,
        kind: usize,
        detail: Option<&str>,
        range: Range<usize>,
        new: &str,
    ) {
        let index = self.values.len();
        let mut fields = vec![
            ("label", Value::string(label)),
            ("kind", uint(kind)),
            ("sortText", Value::string(format!("{index:05}"))),
            (
                "textEdit",
                object([
                    ("range", self.lines.range(self.text, range, self.encoding)),
                    ("newText", Value::string(new)),
                ]),
            ),
        ];
        if let Some(detail) = detail {
            fields.push(("detail", Value::string(detail)));
        }
        self.values.push(object(fields));
    }
}

/// Where the cursor can insert text.
struct Site<'a> {
    /// Text that the item replaces.
    range: Range<usize>,
    /// Text that the user typed before the cursor.
    prefix: &'a str,
    /// The cursor is between quotes.
    quoted: bool,
    /// The string at the cursor has no closing quote.
    unclosed: bool,
}

impl Site<'_> {
    fn string(&self, value: &str) -> String {
        let encoded = write_compact(&Value::string(value));
        let encoded = String::from_utf8_lossy(&encoded);
        let without_open = encoded.strip_prefix('"').unwrap_or(&encoded);
        if !self.quoted {
            encoded.into_owned()
        } else if self.unclosed {
            without_open.to_owned()
        } else {
            without_open
                .strip_suffix('"')
                .unwrap_or(without_open)
                .to_owned()
        }
    }
}

/// Answer `textDocument/completion` for a presets file.
pub(crate) fn completion(
    files: &Files<'_>,
    document_uri: &str,
    text: &str,
    lines: &Lines,
    offset: usize,
    encoding: PositionEncoding,
) -> Value {
    let scan = Scan::new(text, Some(offset));
    let mut items = Items {
        text,
        lines,
        encoding,
        values: Vec::new(),
    };
    complete(files, document_uri, &scan, offset, &mut items);
    features::completion_items(items.values)
}

fn complete(
    files: &Files<'_>,
    document_uri: &str,
    scan: &Scan,
    offset: usize,
    items: &mut Items<'_>,
) -> Option<()> {
    let text = items.text;
    let cursor = scan.cursor.as_ref()?;
    let frame = cursor.stack.last()?;
    let site = match &cursor.token {
        Token::Gap => Site {
            range: offset..offset,
            prefix: "",
            quoted: false,
            unclosed: false,
        },
        Token::Word(word) => Site {
            range: word.clone(),
            prefix: text.get(word.start..offset)?,
            quoted: false,
            unclosed: false,
        },
        Token::String { content, closed } => Site {
            range: content.start..if *closed { content.end } else { offset },
            prefix: text.get(content.start..offset)?,
            quoted: true,
            unclosed: !closed,
        },
    };
    let is_key = frame.object
        && match cursor.token {
            Token::Gap => {
                frame.expect == Expect::Key || (frame.expect == Expect::Comma && cursor.new_line)
            }
            _ => frame.expect != Expect::Value || cursor.colon_follows,
        };
    let mut path = scan.path(&cursor.stack);
    let container = scan.containers.get(frame.container)?;
    let version = scan
        .containers
        .first()
        .and_then(|root| root.value("version"))
        .and_then(|version| version.parse().ok())
        .unwrap_or(13);
    if is_key {
        for key in object_keys(&path, container, version) {
            if !key.starts_with(site.prefix) || container.keys.iter().any(|used| used == key) {
                continue;
            }
            let mut new = site.string(key);
            if !site.quoted && !cursor.colon_follows {
                new.push_str(": ");
            }
            items.push(key, 10, None, site.range.clone(), &new);
        }
        return Some(());
    }
    // Only a value position can follow.
    let expects_value = match cursor.token {
        Token::Gap => frame.expect == Expect::Value,
        _ => !frame.object || frame.expect == Expect::Value,
    };
    if !expects_value {
        return Some(());
    }
    if site.quoted
        && let Some(start) = open_macro(site.prefix)
    {
        let typed = site.prefix.get(start..)?;
        let begin = offset - typed.len();
        for (name, description) in MACROS {
            if !name.starts_with(typed) {
                continue;
            }
            // Replace a closing brace that the editor added after `${`.
            let brace = name.ends_with('}')
                && typed.contains('{')
                && text.get(offset..).is_some_and(|tail| tail.starts_with('}'));
            let end = offset + usize::from(brace);
            items.push(name, 6, Some(description), begin..end, name);
        }
        return Some(());
    }
    path.push(if frame.object {
        frame.key.as_deref()?
    } else {
        ITEM
    });
    // `cursor.stack` holds the root, the section array, and then the preset object.
    let preset = cursor
        .stack
        .get(2)
        .and_then(|frame| scan.containers.get(frame.container));
    let own_name = preset.and_then(|preset| preset.value("name"));
    let mut excluded = BTreeSet::new();
    let section = match path.as_slice() {
        [section, ITEM, "inherits"] | [section, ITEM, "inherits", ITEM] => {
            excluded.extend(own_name);
            excluded.extend(container.values.iter().filter_map(|(key, value)| {
                (key.is_none() && !frame.object).then_some(value.as_str())
            }));
            *section
        }
        [
            "buildPresets" | "testPresets" | "packagePresets",
            ITEM,
            "configurePreset",
        ] => "configurePresets",
        ["workflowPresets", ITEM, "steps", ITEM, "name"] => match container.value("type")? {
            "configure" => "configurePresets",
            "build" => "buildPresets",
            "test" => "testPresets",
            "package" => "packagePresets",
            _ => return Some(()),
        },
        ["workflowPresets", ITEM, "steps", ITEM, "type"] => {
            for kind in ["configure", "build", "test", "package"] {
                if kind.starts_with(site.prefix) {
                    items.push(kind, 12, None, site.range.clone(), &site.string(kind));
                }
            }
            return Some(());
        }
        _ => return Some(()),
    };
    let file = uri::path(document_uri);
    for (name, detail) in preset_names(files, file.as_deref(), scan, section) {
        if name.starts_with(site.prefix) && !excluded.contains(name.as_str()) {
            let new = site.string(&name);
            items.push(&name, 18, Some(&detail), site.range.clone(), &new);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn completion_decodes_escaped_preset_names_and_escapes_insertions() {
        let text = r#"{"version":6,"configurePresets":[{"name":"\u0064ev"},{"name":"two\nlines"}],"buildPresets":[{"name":"build","configurePreset":""}]}"#;
        let offset = text.find(r#"":""}"#).map_or(0, |at| at + 3);
        let result = completion(
            &Files {
                host: &PureHost::default(),
                open: &BTreeMap::new(),
            },
            "file:///work/CMakePresets.json",
            text,
            &Lines::new(text),
            offset,
            PositionEncoding::Utf8,
        );
        assert!(
            result.as_array().is_some_and(|items| {
                [("dev", "dev"), ("two\nlines", r"two\nlines")]
                    .iter()
                    .all(|(label, insertion)| {
                        items.iter().any(|item| {
                            item.get("label").and_then(Value::as_str) == Some(*label)
                                && item
                                    .get("textEdit")
                                    .and_then(|edit| edit.get("newText"))
                                    .and_then(Value::as_str)
                                    == Some(*insertion)
                        })
                    })
            }),
            "{result:?}"
        );
    }
}
