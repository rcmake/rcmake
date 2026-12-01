//! CTest resource allocation.
//!
//! This module reads resource specification files, parses the `RESOURCE_GROUPS`
//! test property, and gives resource slots to tests when the scheduler starts
//! them. The rules follow `ctest(1)` in CMake 4.5.1:
//!
//! - A spec file must have version `1.0` and one `local` socket.
//! - Each test group gets the environment variables
//!   `CTEST_RESOURCE_GROUP_<N>` and `CTEST_RESOURCE_GROUP_<N>_<TYPE>`.
//! - The allocator packs requests round-robin onto the units with the most free
//!   slots, and it tries other packings when the first choice does not fit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use wefti_base::BString;
use wefti_host::{Host, ReadRange, Stream, path};
use wefti_json::{ReadOptions, Value};

use crate::CtestError;
use crate::selection::Plan;

/// Largest spec file that CTest reads.
const MAX_SPEC_BYTES: u64 = 16 * 1024 * 1024;
/// Largest number of groups that one `RESOURCE_GROUPS` value can make.
const MAX_GROUPS: usize = 4096;
/// Largest number of requirements in one `RESOURCE_GROUPS` value.
const MAX_REQUIREMENTS: usize = 65_536;
/// Largest number of search steps for one bin-packing attempt.
const MAX_PACK_STEPS: usize = 1_000_000;

/// The message that `jsoncpp` gives for a document that does not start with a value.
const EXPECTED_VALUE: &str = "Syntax error: value, object or array expected.";

/// One resource request of a test group, for example `widgets:2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Requirement {
    /// The resource type, for example `widgets`.
    pub(crate) kind: BString,
    /// The number of slots that the test needs from one unit.
    pub(crate) slots: u32,
}

/// The requirements of each group of a test, in property order.
pub(crate) type Groups = Vec<Vec<Requirement>>;

/// The capacity of each unit, by resource type and unit ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Spec {
    /// Total slots of each unit, by type and then by ID.
    pub(crate) types: BTreeMap<BString, BTreeMap<BString, u64>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lex {
    Initial,
    GroupsStart,
    ResourceStart,
    ResourceCount,
    GroupsEnd,
    ResourceEnd,
}

/// Parses a `RESOURCE_GROUPS` value.
///
/// The value is a `;`-separated list of groups. Each group is an optional
/// count, then `,`-separated `<type>:<slots>` requests. For example,
/// `2,widgets:1;gadgets:4` gives two groups that need one `widgets` slot each
/// and one group that needs four `gadgets` slots. Returns `None` for a value
/// that the CMake 4.5.1 lexer does not accept.
pub(crate) fn parse_groups(value: &[u8]) -> Option<Groups> {
    let mut state = Lex::Initial;
    let mut groups = Groups::new();
    let mut group = Vec::new();
    let mut count = 1_usize;
    let mut kind = BString::default();
    let mut rest = value;
    let mut requirements = 0_usize;
    let write = |groups: &mut Groups, group: &mut Vec<Requirement>, count: &mut usize| {
        if groups.len().saturating_add(*count) > MAX_GROUPS {
            return None;
        }
        groups.extend(std::iter::repeat_n(group.clone(), *count));
        group.clear();
        *count = 1;
        Some(())
    };
    loop {
        let Some(&first) = rest.first() else {
            match state {
                Lex::Initial | Lex::GroupsStart => {}
                Lex::ResourceStart | Lex::GroupsEnd | Lex::ResourceEnd => {
                    write(&mut groups, &mut group, &mut count)?;
                }
                Lex::ResourceCount => return None,
            }
            return Some(groups);
        };
        let run = |byte: u8| rest.iter().take_while(|&&next| next == byte).count();
        match (state, first) {
            (Lex::Initial | Lex::GroupsStart | Lex::ResourceStart, b'a'..=b'z' | b'_') => {
                let length = rest
                    .iter()
                    .take_while(|&&byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                    .count();
                let (name, tail) = rest.split_at_checked(length)?;
                rest = tail.strip_prefix(b":")?;
                kind = name.into();
                state = Lex::ResourceCount;
            }
            (Lex::Initial | Lex::GroupsStart, b'0'..=b'9') => {
                let (number, tail) = number(rest)?;
                count = usize::try_from(number).ok()?;
                rest = tail;
                state = Lex::GroupsEnd;
            }
            (Lex::ResourceCount, b'0'..=b'9') => {
                let (number, tail) = number(rest)?;
                requirements += 1;
                if requirements > MAX_REQUIREMENTS {
                    return None;
                }
                group.push(Requirement {
                    kind: kind.clone(),
                    slots: number,
                });
                rest = tail;
                state = Lex::ResourceEnd;
            }
            (Lex::GroupsEnd | Lex::ResourceEnd, b',') => {
                rest = rest.get(run(b',')..)?;
                state = Lex::ResourceStart;
            }
            (Lex::Initial | Lex::GroupsStart | Lex::ResourceStart, b';') => {
                rest = rest.get(run(b';')..)?;
                state = Lex::GroupsStart;
            }
            (Lex::GroupsEnd | Lex::ResourceEnd, b';') => {
                rest = rest.get(run(b';')..)?;
                write(&mut groups, &mut group, &mut count)?;
                state = Lex::GroupsStart;
            }
            _ => return None,
        }
    }
}

/// Splits a decimal number from the start of `text`. The number must fit in
/// a signed 32-bit integer, as the CMake lexer stores it in an `int`.
fn number(text: &[u8]) -> Option<(u32, &[u8])> {
    let length = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let (digits, tail) = text.split_at_checked(length)?;
    let value: u32 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    i32::try_from(value).ok()?;
    Some((value, tail))
}

/// Reads and validates the resource spec file `display`, resolved against `dir`.
///
/// On failure, returns the complete CTest message, for example
/// `Could not read/parse resource spec file <file>:\nFile not found: <file>`.
pub(crate) fn read_spec(host: &dyn Host, dir: &Path, display: &[u8]) -> Result<Spec, String> {
    let file = dir.join(path::to_native(display));
    let display = BString::from(display);
    let failure =
        |message: String| format!("Could not read/parse resource spec file {display}:\n{message}");
    let Ok(bytes) = host.read(
        &file,
        ReadRange::All {
            limit: MAX_SPEC_BYTES,
        },
    ) else {
        return Err(failure(format!("File not found: {display}")));
    };
    let name = path::to_native(&display)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let document = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let mut errors = Errors {
        document,
        name,
        messages: Vec::new(),
    };
    match validate(document, &mut errors) {
        Some(spec) => Ok(spec),
        None => Err(failure(errors.messages.join("\n"))),
    }
}

/// One step of a path from the document root to a JSON value.
#[derive(Clone, Copy)]
enum Step<'a> {
    Key(&'a [u8]),
    Index(usize),
}

/// Collects errors in the `cmJSONState` format: `<file>:<line>: <message>`,
/// then the source line and a caret under the column.
struct Errors<'a> {
    document: &'a [u8],
    name: String,
    messages: Vec<String>,
}

impl Errors<'_> {
    fn add(&mut self, message: &str, at: Option<&[Step<'_>]>) {
        let offset = at.and_then(|steps| value_offset(self.document, steps));
        self.add_at_offset(message, offset);
    }

    fn add_at_offset(&mut self, message: &str, offset: Option<usize>) {
        let Some(offset) = offset else {
            self.messages.push(message.to_owned());
            return;
        };
        let (line, column) = locate(self.document, offset);
        let text = self
            .document
            .split(|&byte| byte == b'\n')
            .nth(line.saturating_sub(1))
            .unwrap_or_default();
        let prefix = if self.name.is_empty() {
            String::new()
        } else {
            format!("{}:{line}: ", self.name)
        };
        self.messages.push(format!(
            "{prefix}{message}\n{}\n{:width$}^",
            String::from_utf8_lossy(text),
            "",
            width = column.saturating_sub(1)
        ));
    }
}

/// Returns the one-based line and column of `offset`, as `cmJSONState` counts them.
fn locate(document: &[u8], offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut column = 1;
    let end = offset.min(document.len());
    let prefix = document.get(..end).unwrap_or_default();
    for (index, &byte) in prefix.iter().enumerate() {
        match byte {
            b'\r' if index + 1 < end && prefix.get(index + 1) == Some(&b'\n') => {}
            b'\r' | b'\n' => {
                line += 1;
                column = 1;
            }
            _ => column += 1,
        }
    }
    (line, column)
}

fn validate(document: &[u8], errors: &mut Errors<'_>) -> Option<Spec> {
    if document.is_empty() {
        errors.add("A JSON document cannot be empty", None);
        return None;
    }
    let root = match wefti_json::parse(document, &ReadOptions::default()) {
        Ok(root) => root,
        Err(error) => {
            syntax_errors(document, &error, errors);
            return None;
        }
    };
    if root.as_object().is_none() {
        errors.add("Invalid Object", Some(&[]));
        return None;
    }
    let (major, minor) = match root.get(b"version") {
        None => {
            errors.add("No version specified", None);
            return None;
        }
        Some(version) => {
            if version.as_object().is_none() {
                errors.add("Invalid Object", Some(&[Step::Key(b"version")]));
                return None;
            }
            let mut field = |name: &'static [u8]| match version.get(name) {
                None => {
                    errors.add(
                        &format!(
                            "Missing required field \"{}\" in Object",
                            BString::from(name)
                        ),
                        Some(&[Step::Key(b"version")]),
                    );
                    None
                }
                Some(value) => json_int(value).or_else(|| {
                    errors.add(
                        "Invalid version object",
                        Some(&[Step::Key(b"version"), Step::Key(name)]),
                    );
                    None
                }),
            };
            let major = field(b"major")?;
            let minor = field(b"minor")?;
            (major, minor)
        }
    };
    if major != 1 || minor != 0 {
        return None;
    }
    let Some(local) = root.get(b"local") else {
        errors.add("Invalid socket object", None);
        return None;
    };
    let Some(sockets) = local.as_array() else {
        errors.add("Invalid socket object", Some(&[Step::Key(b"local")]));
        return None;
    };
    let mut valid = true;
    let mut spec = Spec::default();
    for (index, socket) in sockets.iter().enumerate() {
        let at = [Step::Key(b"local"), Step::Index(index)];
        let Some(socket) = socket.as_object() else {
            errors.add("Invalid socket object", Some(&at));
            valid = false;
            continue;
        };
        let mut types = BTreeMap::new();
        for (kind, units) in socket.iter().filter(|(kind, _)| is_identifier(kind)) {
            let at = [at[0], at[1], Step::Key(kind.as_slice())];
            let Some(units) = units.as_array() else {
                errors.add("Invalid resource type object", Some(&at));
                valid = false;
                continue;
            };
            let mut capacities = BTreeMap::new();
            for (position, unit) in units.iter().enumerate() {
                let at = [at[0], at[1], at[2], Step::Index(position)];
                match resource(unit, &at, errors) {
                    Some((id, slots)) => {
                        capacities.insert(id, slots);
                    }
                    None => valid = false,
                }
            }
            types.insert(kind.clone(), capacities);
        }
        if index == 0 {
            spec.types = types;
        }
    }
    if valid && sockets.len() > 1 {
        errors.add("Invalid socket object", Some(&[Step::Key(b"local")]));
        return None;
    }
    valid.then_some(spec)
}

/// Validates one resource object `{"id": ..., "slots": ...}`.
fn resource(unit: &Value, at: &[Step<'_>], errors: &mut Errors<'_>) -> Option<(BString, u64)> {
    let Some(unit) = unit.as_object() else {
        errors.add("Invalid Object", Some(at));
        return None;
    };
    let mut path = at.to_vec();
    let id = match unit.get(b"id".as_slice()) {
        None => {
            errors.add("Missing required field \"id\" in Object", Some(at));
            None
        }
        Some(Value::String(id)) if is_unit_id(id) => Some(id.clone()),
        Some(_) => {
            path.push(Step::Key(b"id"));
            errors.add("Invalid resource object", Some(&path));
            path.pop();
            None
        }
    };
    let slots = match unit.get(b"slots".as_slice()) {
        None => Some(1),
        Some(value) => json_uint(value).or_else(|| {
            path.push(Step::Key(b"slots"));
            errors.add("Invalid resource object", Some(&path));
            None
        }),
    };
    Some((id?, slots?))
}

/// Returns `true` for a resource type name that matches `^[a-z_][a-z0-9_]*$`.
fn is_identifier(name: &[u8]) -> bool {
    name.first()
        .is_some_and(|&first| first.is_ascii_lowercase() || first == b'_')
        && is_unit_id(name)
}

/// Returns `true` for a unit ID that matches `^[a-z0-9_]+$`.
fn is_unit_id(id: &[u8]) -> bool {
    !id.is_empty()
        && id
            .iter()
            .all(|&byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Returns the value as a 32-bit signed integer, as `jsoncpp` `isInt` accepts it.
fn json_int(value: &Value) -> Option<i64> {
    let number = match value {
        Value::Int(number) => *number,
        Value::UInt(number) => i64::try_from(*number).ok()?,
        Value::Real(number) if number.fract() == 0.0 && number.abs() <= f64::from(i32::MAX) => {
            *number as i64
        }
        _ => return None,
    };
    i32::try_from(number).ok().map(i64::from)
}

/// Returns the value as a 32-bit unsigned integer, as `jsoncpp` `isUInt` accepts it.
fn json_uint(value: &Value) -> Option<u64> {
    let number = match value {
        Value::Int(number) => u64::try_from(*number).ok()?,
        Value::UInt(number) => *number,
        Value::Real(number)
            if number.fract() == 0.0 && *number >= 0.0 && *number <= f64::from(u32::MAX) =>
        {
            *number as u64
        }
        _ => return None,
    };
    u32::try_from(number).ok().map(u64::from)
}

/// Adds the errors that `jsoncpp` reports for a document that does not parse.
///
/// When the first value is not valid, `jsoncpp` also reports the next token
/// as extra content, or the document as not a container when nothing follows.
fn syntax_errors(document: &[u8], error: &wefti_json::JsonError, errors: &mut Errors<'_>) {
    let offset = offset_of(document, error.line, error.column);
    errors.add_at_offset(&error.message, Some(offset));
    let start = skip_space(document, 0);
    if error.message != EXPECTED_VALUE || offset != start {
        return;
    }
    let tail = document.get(start..).unwrap_or_default();
    let token = match tail {
        [b'/', b'/', ..] => tail
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(tail.len()),
        [b'/', b'*', rest @ ..] => rest
            .windows(2)
            .position(|pair| pair == b"*/")
            .map_or(tail.len(), |end| end + 4),
        _ => usize::from(!tail.is_empty()),
    };
    let next = start + token;
    match tail
        .get(token..)
        .unwrap_or_default()
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
    {
        Some(extra) => {
            errors.add_at_offset("Extra non-whitespace after JSON value.", Some(next + extra))
        }
        None => errors.add_at_offset(
            "A valid JSON document must be either an array or an object value.",
            Some(0),
        ),
    }
}

/// Converts a one-based line and column to a byte offset.
fn offset_of(document: &[u8], line: u32, column: u32) -> usize {
    let mut offset = 0;
    for _ in 1..line {
        match document
            .get(offset..)
            .and_then(|rest| rest.iter().position(|&byte| byte == b'\n'))
        {
            Some(end) => offset += end + 1,
            None => return document.len(),
        }
    }
    (offset + column.saturating_sub(1) as usize).min(document.len())
}

/// Skips whitespace and comments from `offset`.
fn skip_space(document: &[u8], mut offset: usize) -> usize {
    loop {
        match document.get(offset..).unwrap_or_default() {
            [byte, ..] if byte.is_ascii_whitespace() => offset += 1,
            [b'/', b'/', rest @ ..] => {
                offset += 2 + rest
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .unwrap_or(rest.len());
            }
            [b'/', b'*', rest @ ..] => {
                offset += 2 + rest
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .map_or(rest.len(), |end| end + 2);
            }
            _ => return offset,
        }
    }
}

/// Returns the offset just after the value that starts at `start`.
fn skip_value(document: &[u8], start: usize) -> Option<usize> {
    match *document.get(start)? {
        b'"' => skip_string(document, start),
        b'{' | b'[' => {
            let mut depth = 0_usize;
            let mut offset = start;
            loop {
                match *document.get(offset)? {
                    b'"' => {
                        offset = skip_string(document, offset)?;
                        continue;
                    }
                    b'/' if matches!(document.get(offset + 1), Some(b'/' | b'*')) => {
                        offset = skip_space(document, offset);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        if depth == 0 {
                            return Some(offset + 1);
                        }
                    }
                    _ => {}
                }
                offset += 1;
            }
        }
        _ => {
            let rest = document.get(start..)?;
            let length = rest
                .iter()
                .position(|&byte| {
                    matches!(byte, b',' | b'}' | b']' | b'/') || byte.is_ascii_whitespace()
                })
                .unwrap_or(rest.len());
            Some(start + length.max(1))
        }
    }
}

/// Returns the offset just after the string that starts at `start`.
fn skip_string(document: &[u8], start: usize) -> Option<usize> {
    let mut offset = start + 1;
    loop {
        match *document.get(offset)? {
            b'\\' => offset += 2,
            b'"' => return Some(offset + 1),
            _ => offset += 1,
        }
    }
}

/// Returns the start offset of the value at `steps` from the document root.
///
/// For a key that occurs more than once, this uses the last occurrence, as
/// the parser keeps the last value.
fn value_offset(document: &[u8], steps: &[Step<'_>]) -> Option<usize> {
    let mut offset = skip_space(document, 0);
    for step in steps {
        let open = *document.get(offset)?;
        let mut cursor = skip_space(document, offset + 1);
        let mut found = None;
        let mut index = 0;
        while !matches!(document.get(cursor), Some(b'}' | b']') | None) {
            let value = match (open, step) {
                (b'{', Step::Key(key)) => {
                    let end = skip_string(document, cursor)?;
                    let name =
                        wefti_json::parse(document.get(cursor..end)?, &ReadOptions::default()).ok();
                    cursor = skip_space(document, end);
                    if document.get(cursor) != Some(&b':') {
                        return None;
                    }
                    let value = skip_space(document, cursor + 1);
                    if name.as_ref().and_then(Value::as_bytes) == Some(key) {
                        found = Some(value);
                    }
                    value
                }
                (b'[', Step::Index(wanted)) => {
                    if index == *wanted {
                        found = Some(cursor);
                    }
                    index += 1;
                    cursor
                }
                _ => return None,
            };
            let next = skip_space(document, skip_value(document, value)?);
            if next <= cursor {
                return None;
            }
            cursor = next;
            if document.get(cursor) == Some(&b',') {
                cursor = skip_space(document, cursor + 1);
            }
        }
        offset = found?;
    }
    Some(offset)
}

/// The free and total slots of one unit.
#[derive(Clone, Copy, Debug)]
struct Unit {
    total: u64,
    locked: u64,
}

impl Unit {
    fn free(self) -> u64 {
        self.total.saturating_sub(self.locked)
    }
}

/// Why a test can never get the resources of one type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shortage {
    /// The spec file has no resources of this type.
    NoType,
    /// The units of this type cannot hold the requested slots.
    Insufficient,
}

/// The units that one test holds: for each group, the `(id, slots)` pairs of each type.
pub(crate) type Allocation = Vec<BTreeMap<BString, Vec<(BString, u64)>>>;

/// The slots of each resource unit, and the slots that running tests lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct Allocator {
    units: BTreeMap<BString, BTreeMap<BString, Unit>>,
}

impl Allocator {
    /// Makes an allocator with all units of `spec` free.
    pub(crate) fn new(spec: &Spec) -> Self {
        let units = spec
            .types
            .iter()
            .map(|(kind, units)| {
                let units = units
                    .iter()
                    .map(|(id, &total)| (id.clone(), Unit { total, locked: 0 }))
                    .collect();
                (kind.clone(), units)
            })
            .collect();
        Self { units }
    }

    /// Returns the types that `groups` cannot get from the free units.
    ///
    /// CTest calls this when all units are free, so a type in the result is
    /// one that the test can never get.
    pub(crate) fn shortages(&self, groups: &Groups) -> BTreeMap<BString, Shortage> {
        let mut shortages = BTreeMap::new();
        for (kind, requests) in requests(groups) {
            match self.units.get(&kind) {
                None => {
                    shortages.insert(kind, Shortage::NoType);
                }
                Some(units) if pack(units, &requests).is_none() => {
                    shortages.insert(kind, Shortage::Insufficient);
                }
                Some(_) => {}
            }
        }
        shortages
    }

    /// Finds units for `groups` among the free slots, without locking them.
    pub(crate) fn plan(&self, groups: &Groups) -> Option<Allocation> {
        let mut allocation = vec![BTreeMap::new(); groups.len()];
        for (kind, requests) in requests(groups) {
            let units = self.units.get(&kind)?;
            let ids = pack(units, &requests)?;
            for ((group, slots), id) in requests.into_iter().zip(ids) {
                allocation
                    .get_mut(group)?
                    .entry(kind.clone())
                    .or_insert_with(Vec::new)
                    .push((id, slots));
            }
        }
        Some(allocation)
    }

    /// Locks the units of `allocation`. Returns `false` if a unit does not have the slots.
    pub(crate) fn lock(&mut self, allocation: &Allocation) -> bool {
        let mut next = self.units.clone();
        for (kind, id, slots) in entries(allocation) {
            let Some(unit) = next.get_mut(kind).and_then(|units| units.get_mut(id)) else {
                return false;
            };
            if unit.free() < slots {
                return false;
            }
            unit.locked += slots;
        }
        self.units = next;
        true
    }

    /// Frees the units of `allocation`.
    pub(crate) fn unlock(&mut self, allocation: &Allocation) {
        for (kind, id, slots) in entries(allocation) {
            if let Some(unit) = self.units.get_mut(kind).and_then(|units| units.get_mut(id)) {
                unit.locked = unit.locked.saturating_sub(slots);
            }
        }
    }
}

fn entries(allocation: &Allocation) -> impl Iterator<Item = (&BString, &BString, u64)> {
    allocation.iter().flat_map(|group| {
        group
            .iter()
            .flat_map(|(kind, units)| units.iter().map(move |(id, slots)| (kind, id, *slots)))
    })
}

/// Lists the `(group, slots)` requests of each type, in group and property order.
fn requests(groups: &Groups) -> BTreeMap<BString, Vec<(usize, u64)>> {
    let mut requests = BTreeMap::<BString, Vec<(usize, u64)>>::new();
    for (index, group) in groups.iter().enumerate() {
        for requirement in group {
            requests
                .entry(requirement.kind.clone())
                .or_default()
                .push((index, u64::from(requirement.slots)));
        }
    }
    requests
}

/// One level of the bin-packing search.
struct Frame {
    free: Vec<u64>,
    order: Vec<usize>,
    index: usize,
}

/// Packs `requests` onto `units` and returns the unit ID for each request.
///
/// The search places the largest request first. It tries the units with the
/// most free slots first, and after each choice it moves that unit down the
/// order until the order is sorted again. When a choice leads to no
/// solution, it tries the next unit with a different number of free slots.
fn pack(units: &BTreeMap<BString, Unit>, requests: &[(usize, u64)]) -> Option<Vec<BString>> {
    let ids: Vec<&BString> = units.keys().collect();
    let free: Vec<u64> = units.values().map(|unit| unit.free()).collect();
    let mut needs: Vec<(usize, u64)> = requests
        .iter()
        .enumerate()
        .map(|(request, &(_, slots))| (request, slots))
        .collect();
    wefti_base::sort::sort_by_key_dyn(&mut needs, |&(_, slots)| std::cmp::Reverse(slots));
    let mut order: Vec<usize> = (0..ids.len()).collect();
    wefti_base::sort::sort_by_key_dyn(&mut order, |&unit| {
        std::cmp::Reverse(free.get(unit).copied().unwrap_or(0))
    });
    let mut chosen = vec![0_usize; requests.len()];
    let mut frames = vec![Frame {
        free,
        order,
        index: 0,
    }];
    for _ in 0..MAX_PACK_STEPS {
        let depth = frames.len().checked_sub(1)?;
        let &(request, need) = needs.get(depth)?;
        let frame = frames.last_mut()?;
        let Some(&unit) = frame.order.get(frame.index) else {
            frames.pop();
            advance(frames.last_mut()?);
            continue;
        };
        if frame.free.get(unit).copied().unwrap_or(0) < need {
            advance(frame);
            continue;
        }
        *chosen.get_mut(request)? = unit;
        if depth + 1 >= needs.len() {
            return chosen
                .into_iter()
                .map(|unit| ids.get(unit).map(|id| (*id).clone()))
                .collect();
        }
        let mut free = frame.free.clone();
        *free.get_mut(unit)? -= need;
        let mut order = frame.order.clone();
        let mut position = frame.index;
        while let Some(&next) = order.get(position + 1) {
            if free.get(next) <= free.get(unit) {
                break;
            }
            order.swap(position, position + 1);
            position += 1;
        }
        frames.push(Frame {
            free,
            order,
            index: 0,
        });
    }
    None
}

/// Moves `frame` to the next unit that has a different number of free slots.
fn advance(frame: &mut Frame) {
    let current = frame
        .order
        .get(frame.index)
        .and_then(|&unit| frame.free.get(unit))
        .copied();
    frame.index += 1;
    while frame
        .order
        .get(frame.index)
        .and_then(|&unit| frame.free.get(unit))
        .copied()
        == current
        && current.is_some()
    {
        frame.index += 1;
    }
}

/// Returns the environment of a test that holds `allocation`, sorted by name.
///
/// For example, one group with two `widgets` units gives
/// `CTEST_RESOURCE_GROUP_COUNT=1`, `CTEST_RESOURCE_GROUP_0=widgets`, and
/// `CTEST_RESOURCE_GROUP_0_WIDGETS=id:0,slots:1;id:2,slots:2`.
pub(crate) fn environment(allocation: &Allocation) -> Vec<(BString, BString)> {
    let mut variables = vec![(
        BString::from("CTEST_RESOURCE_GROUP_COUNT"),
        BString::from(allocation.len().to_string()),
    )];
    for (index, group) in allocation.iter().enumerate() {
        let prefix = format!("CTEST_RESOURCE_GROUP_{index}");
        let kinds: Vec<String> = group.keys().map(ToString::to_string).collect();
        variables.push((prefix.clone().into(), kinds.join(",").into()));
        for (kind, units) in group {
            let value: Vec<String> = units
                .iter()
                .map(|(id, slots)| format!("id:{id},slots:{slots}"))
                .collect();
            variables.push((
                format!("{prefix}_{}", BString::from(kind.to_ascii_uppercase())).into(),
                value.join(";").into(),
            ));
        }
    }
    variables.sort();
    variables
}

/// What CTest does with a test that can never get its resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorAction {
    /// The test does not run and counts as a failure.
    Fail,
    /// The test is skipped.
    Skip,
}

impl ErrorAction {
    fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"FAIL" => Some(Self::Fail),
            b"SKIP" => Some(Self::Skip),
            _ => None,
        }
    }
}

/// The resource settings that a `CTestTestfile.cmake` sets.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestfileSettings {
    /// The `CTEST_RESOURCE_SPEC_FILE` value.
    pub(crate) spec_file: Option<BString>,
    /// The `CTEST_RESOURCE_ERROR_ACTION` value.
    pub(crate) error_action: Option<BString>,
}

/// A test that can never get its resources, and what to do with it.
pub(crate) struct Refusal {
    /// The `Insufficient resources for test ...` message.
    pub(crate) message: String,
    /// The action for the test.
    pub(crate) action: ErrorAction,
}

/// The resource state of one test run.
pub(crate) struct Resources {
    groups: Vec<Groups>,
    actions: Vec<Option<ErrorAction>>,
    default_action: ErrorAction,
    names: Vec<BString>,
    spec_file: BString,
    allocator: Option<Allocator>,
    shortages: Vec<BTreeMap<BString, Shortage>>,
    held: BTreeMap<usize, Allocation>,
    generator: Option<(usize, BString)>,
}

impl Resources {
    /// Reads the resource settings of `plan` and loads the spec file `spec_file`.
    ///
    /// # Errors
    ///
    /// Returns [`CtestError::Resource`] for a `GENERATED_RESOURCE_SPEC_FILE`
    /// setup that is not valid, for a spec file that cannot be read, and for a
    /// `RESOURCE_GROUPS` value that does not parse.
    pub(crate) fn new(
        host: &dyn Host,
        dir: &Path,
        plan: &Plan,
        spec_file: Option<&BString>,
    ) -> Result<Self, CtestError> {
        let refuse = |message: String| CtestError::Resource(message);
        let settings = &plan.testfile;
        let default_action = match settings.error_action.as_deref() {
            None => ErrorAction::Fail,
            Some(value) => ErrorAction::parse(value).unwrap_or_else(|| {
                host.write_out(
                    Stream::Stderr,
                    format!(
                        "Invalid value for CTEST_RESOURCE_ERROR_ACTION: {}\n",
                        BString::from(value.as_slice())
                    )
                    .as_bytes(),
                );
                ErrorAction::Fail
            }),
        };
        let mut groups = Vec::with_capacity(plan.tests.len());
        let mut actions = Vec::with_capacity(plan.tests.len());
        for test in &plan.tests {
            let value = test.property(b"RESOURCE_GROUPS");
            groups.push(parse_groups(value).ok_or_else(|| {
                refuse(format!(
                    "Invalid RESOURCE_GROUPS property \"{}\" for test \"{}\"",
                    BString::from(value),
                    test.name
                ))
            })?);
            let action = test.property(b"RESOURCE_ERROR_ACTION");
            actions.push(if action.is_empty() {
                None
            } else {
                Some(ErrorAction::parse(action).ok_or_else(|| {
                    refuse(format!(
                        "Invalid value for CTEST_RESOURCE_ERROR_ACTION: {}",
                        BString::from(action)
                    ))
                })?)
            });
        }
        let mut generator = None;
        for (id, test) in plan.tests.iter().enumerate() {
            let file = test.property(b"GENERATED_RESOURCE_SPEC_FILE");
            if file.is_empty() {
                continue;
            }
            if generator.is_some() {
                return Err(refuse(
                    "Only one test may define the GENERATED_RESOURCE_SPEC_FILE property".into(),
                ));
            }
            let fixtures: BTreeSet<_> = test.list(b"FIXTURES_SETUP").into_iter().collect();
            let mut fixtures = fixtures.into_iter();
            let (Some(fixture), None) = (fixtures.next(), fixtures.next()) else {
                return Err(refuse(
                    "Test that defines GENERATED_RESOURCE_SPEC_FILE must have exactly one FIXTURES_SETUP".into(),
                ));
            };
            generator = Some((id, BString::from(file), fixture));
        }
        if let Some((_, _, fixture)) = &generator {
            let missing = plan.tests.iter().zip(&groups).any(|(test, groups)| {
                !groups.is_empty() && !test.list(b"FIXTURES_REQUIRED").contains(fixture)
            });
            if missing {
                return Err(refuse(
                    "All tests that have RESOURCE_GROUPS must include the resource spec generator fixture in their FIXTURES_REQUIRED".into(),
                ));
            }
        }
        let spec_file = spec_file
            .filter(|file| !file.is_empty())
            .or(settings.spec_file.as_ref().filter(|file| !file.is_empty()));
        let mut resources = Self {
            shortages: vec![BTreeMap::new(); plan.tests.len()],
            names: plan.tests.iter().map(|test| test.name.clone()).collect(),
            groups,
            actions,
            default_action,
            spec_file: BString::default(),
            allocator: None,
            held: BTreeMap::new(),
            generator: generator.map(|(id, file, _)| (id, file)),
        };
        if let Some(file) = spec_file {
            if resources.generator.is_some() {
                return Err(refuse(
                    "GENERATED_RESOURCE_SPEC_FILE test property cannot be used in conjunction with ResourceSpecFile option".into(),
                ));
            }
            resources.load(host, dir, file).map_err(refuse)?;
        }
        Ok(resources)
    }

    /// Loads the spec file `file` and finds the tests that can never get their resources.
    fn load(&mut self, host: &dyn Host, dir: &Path, file: &[u8]) -> Result<(), String> {
        let spec = read_spec(host, dir, file)?;
        let allocator = Allocator::new(&spec);
        self.shortages = self
            .groups
            .iter()
            .map(|groups| allocator.shortages(groups))
            .collect();
        self.spec_file = file.into();
        self.allocator = Some(allocator);
        Ok(())
    }

    /// Returns `true` if the test `id` can start now with the free units.
    pub(crate) fn can_start(&self, id: usize) -> bool {
        let Some(allocator) = &self.allocator else {
            return true;
        };
        if self
            .shortages
            .get(id)
            .is_some_and(|shortages| !shortages.is_empty())
        {
            return true;
        }
        self.groups
            .get(id)
            .is_some_and(|groups| allocator.plan(groups).is_some())
    }

    /// Returns the refusal for a test that can never get its resources.
    pub(crate) fn refusal(&self, id: usize) -> Option<Refusal> {
        let allocator = self.allocator.as_ref()?;
        let shortages = self.shortages.get(id).filter(|list| !list.is_empty())?;
        let groups = self.groups.get(id)?;
        let name = self.names.get(id)?;
        let mut message = format!("Insufficient resources for test {name}:\n\n");
        for (kind, shortage) in shortages {
            match shortage {
                Shortage::NoType => {
                    message.push_str(&format!(
                        "  Test requested resources of type '{kind}' which does not exist\n"
                    ));
                }
                Shortage::Insufficient => {
                    message.push_str(&format!(
                        "  Test requested resources of type '{kind}' in the following amounts:\n"
                    ));
                    for requirement in groups.iter().flatten().filter(|req| &req.kind == kind) {
                        message.push_str(&format!(
                            "    {} {}\n",
                            requirement.slots,
                            plural(u64::from(requirement.slots))
                        ));
                    }
                    message.push_str("  but only the following units were available:\n");
                    for (id, unit) in allocator.units.get(kind).into_iter().flatten() {
                        message.push_str(&format!(
                            "    '{id}': {} {}\n",
                            unit.total,
                            plural(unit.total)
                        ));
                    }
                }
            }
            message.push('\n');
        }
        message.push_str(&format!("Resource spec file:\n\n  {}", self.spec_file));
        let action = self
            .actions
            .get(id)
            .copied()
            .flatten()
            .unwrap_or(self.default_action);
        Some(Refusal { message, action })
    }

    /// Locks the units for the test `id` and returns its resource environment.
    ///
    /// Returns `None` when no spec file is in use. Then the test must not see
    /// `CTEST_RESOURCE_GROUP_COUNT`.
    pub(crate) fn start(&mut self, id: usize) -> Option<Vec<(BString, BString)>> {
        let allocator = self.allocator.as_mut()?;
        let groups = self.groups.get(id)?;
        let allocation = allocator
            .plan(groups)
            .unwrap_or_else(|| vec![BTreeMap::new(); groups.len()]);
        if !allocator.lock(&allocation) {
            return Some(environment(&vec![BTreeMap::new(); groups.len()]));
        }
        let variables = environment(&allocation);
        self.held.insert(id, allocation);
        Some(variables)
    }

    /// Frees the units of the test `id`.
    pub(crate) fn finish(&mut self, id: usize) {
        if let (Some(allocator), Some(allocation)) =
            (self.allocator.as_mut(), self.held.remove(&id))
        {
            allocator.unlock(&allocation);
        }
    }

    /// Returns the generated spec file if `id` is the test that writes it.
    pub(crate) fn generated_file(&self, id: usize) -> Option<&BString> {
        self.generator
            .as_ref()
            .filter(|(generator, _)| *generator == id)
            .map(|(_, file)| file)
    }

    /// Loads the spec file that the generator test wrote.
    ///
    /// # Errors
    ///
    /// Returns the `Could not read/parse resource spec file` message.
    pub(crate) fn load_generated(
        &mut self,
        host: &dyn Host,
        dir: &Path,
        id: usize,
    ) -> Result<(), String> {
        let Some(file) = self.generated_file(id).cloned() else {
            return Ok(());
        };
        self.load(host, dir, &file)
    }
}

fn plural(count: u64) -> &'static str {
    if count == 1 { "slot" } else { "slots" }
}

#[cfg(test)]
mod tests;
