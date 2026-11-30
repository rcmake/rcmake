//! Edit the application manifest and merge the manifests of Android archives.
//!
//! The manifest is edited as text, not parsed as XML. This is enough for the
//! attributes and elements that the generator changes, which are all known.
//! A `<` cannot occur inside a start tag, so each scan stops at the next one
//! and the work stays linear on malformed input.
//!
//! The merge is a small part of the Gradle manifest merger:
//!
//! - An element that is already declared under the same `android:name` is left out.
//! - The children of a component that is declared again move into the first one.
//! - An element with `tools:node="remove"` is not merged and keeps others out.
//! - All other `tools:` attributes are dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use rcmake_base::{BString, ByteSlice};

/// Elements merged at the top level. `<queries>` is taken as a whole, so that
/// the `<provider>` it may hold is not read as a component.
const TOP_LEVEL: &[&[u8]] = &[
    b"permission",
    b"uses-permission",
    b"uses-permission-sdk-23",
    b"uses-feature",
    b"queries",
];
/// Elements with a class name.
const COMPONENTS: &[&[u8]] = &[
    b"activity",
    b"activity-alias",
    b"service",
    b"receiver",
    b"provider",
];
/// Other elements merged into `<application>`.
const OTHER_APPLICATION: &[&[u8]] = &[b"meta-data", b"uses-library", b"uses-native-library"];
/// Largest merged manifest.
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

/// A fatal manifest error: the line of the message in `CPackAPK.cmake` and its text.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ManifestError {
    pub(super) line: u32,
    pub(super) message: String,
}

fn fail(line: u32, message: impl Into<String>) -> ManifestError {
    ManifestError {
        line,
        message: message.into(),
    }
}

/// The values that the configuration writes into the manifest.
#[derive(Default)]
pub(super) struct Settings {
    /// Path of the application manifest, for messages.
    pub(super) display_path: BString,
    /// `CPACK_APK_PACKAGE`.
    pub(super) package: Option<BString>,
    /// `CPACK_APK_MANIFEST_PLACEHOLDERS`.
    pub(super) placeholders: Vec<BString>,
    pub(super) version_code: Option<BString>,
    pub(super) version_name: Option<BString>,
    pub(super) min_sdk: Option<BString>,
    pub(super) target_sdk: Option<BString>,
}

/// The finished manifest.
#[derive(Debug)]
pub(super) struct Merged {
    pub(super) content: Vec<u8>,
    /// A numeric `android:minSdkVersion`, which `d8` needs.
    pub(super) min_sdk: Option<BString>,
    /// Packages of the archives other than the application package.
    pub(super) library_packages: Vec<BString>,
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn ends_name(byte: u8) -> bool {
    is_space(byte) || matches!(byte, b'/' | b'>')
}

fn from(content: &[u8], at: usize) -> &[u8] {
    content.get(at..).unwrap_or_default()
}

fn part(content: &[u8], range: Range<usize>) -> &[u8] {
    content.get(range).unwrap_or_default()
}

fn skip_space(content: &[u8], mut at: usize) -> usize {
    while content.get(at).copied().is_some_and(is_space) {
        at += 1;
    }
    at
}

fn trim_end_space(content: &[u8]) -> usize {
    let mut end = content.len();
    while end > 0 && content.get(end - 1).copied().is_some_and(is_space) {
        end -= 1;
    }
    end
}

/// The end of the start tag whose element name ends at `at`.
fn tag_end(content: &[u8], at: usize) -> Option<usize> {
    match *content.get(at)? {
        b'>' => Some(at + 1),
        b'/' => (content.get(at + 1) == Some(&b'>')).then_some(at + 2),
        byte if is_space(byte) => {
            let mut quote = None;
            for (offset, &byte) in from(content, at).iter().enumerate() {
                match (quote, byte) {
                    (_, b'<') => return None,
                    (Some(open), byte) if byte == open => quote = None,
                    (Some(_), _) => {}
                    (None, b'"' | b'\'') => quote = Some(byte),
                    (None, b'>') => return Some(at + offset + 1),
                    (None, _) => {}
                }
            }
            None
        }
        _ => None,
    }
}

/// The first start tag of the element `name`.
fn find_tag(content: &[u8], name: &[u8]) -> Option<Range<usize>> {
    let mut open = vec![b'<'];
    open.extend_from_slice(name);
    content
        .find_iter(&open)
        .find_map(|start| Some(start..tag_end(content, start + open.len())?))
}

/// The length of the name in a tag that starts at `<`.
fn name_end(content: &[u8]) -> usize {
    1 + from(content, 1)
        .iter()
        .position(|&byte| ends_name(byte) || byte == b'<')
        .unwrap_or_else(|| content.len().saturating_sub(1))
}

/// The name and the length of the start tag at the beginning of `content`.
fn start_tag(content: &[u8]) -> Option<(&[u8], usize)> {
    if content.first() != Some(&b'<') {
        return None;
    }
    let name = name_end(content);
    if name == 1 {
        return None;
    }
    Some((part(content, 1..name), tag_end(content, name)?))
}

/// The next start tag of any element at or after `at`.
fn next_tag(content: &[u8], mut at: usize) -> Option<(Range<usize>, &[u8])> {
    while let Some(offset) = from(content, at).find_byte(b'<') {
        let start = at + offset;
        let rest = from(content, start);
        if rest.get(1).is_some_and(u8::is_ascii_alphabetic)
            && let Some((name, length)) = start_tag(rest)
        {
            return Some((start..start + length, name));
        }
        at = start + 1;
    }
    None
}

/// The first `attribute="value"` of a tag, with its leading space.
fn attribute_match(tag: &[u8], attribute: &[u8]) -> Option<(Range<usize>, Range<usize>)> {
    (0..tag.len())
        .filter(|&at| tag.get(at).copied().is_some_and(is_space))
        .find_map(|at| {
            let rest = from(tag, at + 1).strip_prefix(attribute)?;
            let after_name = tag.len() - rest.len();
            let equals = skip_space(tag, after_name);
            if tag.get(equals) != Some(&b'=') {
                return None;
            }
            let open = skip_space(tag, equals + 1);
            let quote = *tag.get(open).filter(|byte| matches!(byte, b'"' | b'\''))?;
            let close = open + 1 + from(tag, open + 1).find_byte(quote)?;
            Some((at..close + 1, open + 1..close))
        })
}

/// The value of an attribute, or an empty string.
fn attribute<'a>(tag: &'a [u8], name: &str) -> &'a [u8] {
    attribute_match(tag, name.as_bytes()).map_or(b"", |(_, value)| part(tag, value))
}

fn escape(value: &[u8]) -> Vec<u8> {
    value
        .replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("\"", "&quot;")
}

/// Set or add an attribute of a start tag.
fn set_tag_attribute(tag: &[u8], name: &str, value: &[u8]) -> Vec<u8> {
    let mut assignment = format!(" {name}=\"").into_bytes();
    assignment.extend(escape(value));
    assignment.push(b'"');
    let (head, tail) = match attribute_match(tag, name.as_bytes()) {
        Some((whole, _)) => (whole.start, whole.end),
        None => {
            let end = name_end(tag);
            (end, end)
        }
    };
    [part(tag, 0..head), &assignment, from(tag, tail)].concat()
}

/// Replace the first occurrence of `old`.
fn replace_first(content: &mut Vec<u8>, old: &[u8], new: &[u8]) {
    if let Some(at) = content.find(old) {
        content.splice(at..at + old.len(), new.iter().copied());
    }
}

fn insert_before(
    content: &mut Vec<u8>,
    marker: &[u8],
    text: &[u8],
    reverse: bool,
) -> Result<(), ManifestError> {
    let at = if reverse {
        content.rfind(marker)
    } else {
        content.find(marker)
    };
    let at = at.ok_or_else(|| {
        fail(
            574,
            format!("CPack APK: No '{}' in the manifest.", marker.as_bstr()),
        )
    })?;
    content.splice(at..at, text.iter().copied());
    Ok(())
}

/// Set an attribute of the first `element`. A missing `<uses-sdk>` is added.
fn set_manifest_attribute(
    content: &mut Vec<u8>,
    element: &str,
    name: &str,
    value: &[u8],
) -> Result<(), ManifestError> {
    let missing = || fail(613, format!("CPack APK: No <{element}> in the manifest."));
    let tag = match find_tag(content, element.as_bytes()) {
        Some(tag) => tag,
        None => {
            if element != "uses-sdk" {
                return Err(missing());
            }
            let manifest = find_tag(content, b"manifest").ok_or_else(missing)?;
            content.splice(
                manifest.end..manifest.end,
                b"\n  <uses-sdk/>".iter().copied(),
            );
            find_tag(content, element.as_bytes()).ok_or_else(missing)?
        }
    };
    let new = set_tag_attribute(part(content, tag.clone()), name, value);
    content.splice(tag, new);
    Ok(())
}

/// Resolve the Gradle-style `${<name>}` placeholders.
fn apply_placeholders(
    content: &mut Vec<u8>,
    placeholders: &[BString],
) -> Result<(), ManifestError> {
    for placeholder in placeholders {
        let Some((name, value)) = placeholder
            .split_once_str("=")
            .filter(|(name, _)| !name.is_empty())
        else {
            return Err(fail(
                633,
                format!(
                    "CPack APK: CPACK_APK_MANIFEST_PLACEHOLDERS entry '{placeholder}' is not of the form <name>=<value>."
                ),
            ));
        };
        replace_all(content, &[b"${", name, b"}"].concat(), value)?;
    }
    Ok(())
}

fn replace_all(content: &mut Vec<u8>, old: &[u8], new: &[u8]) -> Result<(), ManifestError> {
    let count = content.find_iter(old).count();
    if count == 0 {
        return Ok(());
    }
    let length = content
        .len()
        .saturating_add(count.saturating_mul(new.len()));
    if length > OUTPUT_LIMIT {
        return Err(fail(633, "CPack APK: The manifest is too large."));
    }
    *content = content.replace(old, new);
    Ok(())
}

fn strip_comments(content: &[u8]) -> Result<Vec<u8>, ManifestError> {
    let mut kept = Vec::with_capacity(content.len());
    let mut at = 0;
    while let Some(offset) = from(content, at).find("<!--") {
        let start = at + offset;
        kept.extend_from_slice(part(content, at..start));
        let end = from(content, start)
            .find("-->")
            .ok_or_else(|| fail(653, "CPack APK: Unterminated comment in a manifest."))?;
        at = start + end + 3;
    }
    kept.extend_from_slice(from(content, at));
    Ok(kept)
}

/// Qualify a class name the way Android does: a name that starts with a dot,
/// or that has none, is relative to the package.
fn qualify(name: &[u8], package: &[u8]) -> Vec<u8> {
    if name.starts_with(b".") {
        [package, name].concat()
    } else if !name.is_empty() && !name.contains(&b'.') {
        [package, b".", name].concat()
    } else {
        name.to_vec()
    }
}

/// The end of the element whose start tag is `0..tag`, when it is not self-closing.
/// Elements of the same kind do not nest, so the first end tag belongs to it.
fn end_tag(content: &[u8], name: &[u8]) -> Option<usize> {
    let close = [b"</", name, b">"].concat();
    content.find(&close).map(|at| at + close.len())
}

fn self_closing(tag: &[u8]) -> bool {
    tag.ends_with(b"/>")
}

/// Drop the indentation of an element that is removed.
fn drop_indentation(text: &mut Vec<u8>) {
    let mut end = text.len();
    while end > 0 && text.get(end - 1).is_some_and(|b| matches!(b, b' ' | b'\t')) {
        end -= 1;
    }
    if end > 0 && text.get(end - 1) == Some(&b'\n') {
        text.truncate(end - 1);
    }
}

/// Drop the elements marked `tools:node="remove"` from inside an element.
fn drop_removed_children(snippet: &[u8]) -> Result<Vec<u8>, ManifestError> {
    // The caller looks at the element itself.
    let mut at = start_tag(snippet).map_or(0, |(_, length)| length);
    let mut kept = part(snippet, 0..at).to_vec();
    while let Some((range, name)) = next_tag(snippet, at) {
        let tag = part(snippet, range.clone());
        let before = part(snippet, at..range.start);
        at = range.end;
        if !attribute(tag, "tools:node").starts_with(b"remove") {
            kept.extend_from_slice(before);
            kept.extend_from_slice(tag);
            continue;
        }
        let mut before = before.to_vec();
        drop_indentation(&mut before);
        kept.extend(before);
        if !self_closing(tag) {
            at += end_tag(from(snippet, at), name).ok_or_else(|| {
                fail(
                    715,
                    format!(
                        "CPack APK: No </{}> for '{}' in a manifest.",
                        name.as_bstr(),
                        tag.as_bstr()
                    ),
                )
            })?;
        }
    }
    kept.extend_from_slice(from(snippet, at));
    Ok(kept)
}

/// The place of each child element of an element.
fn child_elements(snippet: &[u8]) -> Result<Vec<Range<usize>>, ManifestError> {
    let mut children = Vec::new();
    let Some((_, mut at)) = start_tag(snippet) else {
        return Ok(children);
    };
    if self_closing(part(snippet, 0..at)) {
        return Ok(children);
    }
    // The end tag of the element itself ends the walk.
    while let Some(offset) = from(snippet, at).find_byte(b'<') {
        let start = at + offset;
        let rest = from(snippet, start);
        if !rest.get(1).is_some_and(u8::is_ascii_alphabetic) {
            break;
        }
        let Some((name, tag_length)) = start_tag(rest) else {
            break;
        };
        let length = if self_closing(part(rest, 0..tag_length)) {
            tag_length
        } else {
            end_tag(rest, name).ok_or_else(|| {
                let name = name.as_bstr();
                fail(
                    752,
                    format!("CPack APK: No </{name}> for <{name}> in a manifest."),
                )
            })?
        };
        children.push(start..start + length);
        at = start + length;
    }
    Ok(children)
}

/// The identity under which an element is merged.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    /// The element name and `android:name`.
    Named(Vec<u8>, Vec<u8>),
    /// The content of an element with no `android:name`.
    Content(Vec<u8>),
}

fn remove_tool_attributes(content: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(content.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(offset) = from(content, at).find("tools:") {
        let name = at + offset;
        at = name + 6;
        if name == 0 || !content.get(name - 1).copied().is_some_and(is_space) {
            continue;
        }
        let mut end = at;
        while content.get(end).is_some_and(u8::is_ascii_alphabetic) {
            end += 1;
        }
        if end == at {
            continue;
        }
        let equals = skip_space(content, end);
        if content.get(equals) != Some(&b'=') {
            continue;
        }
        let open = skip_space(content, equals + 1);
        let Some(&quote) = content.get(open).filter(|b| matches!(b, b'"' | b'\'')) else {
            continue;
        };
        let Some(length) = from(content, open + 1).find_byte(quote) else {
            continue;
        };
        kept.extend_from_slice(part(content, copied..name - 1));
        copied = open + length + 2;
        at = copied;
    }
    kept.extend_from_slice(from(content, copied));
    kept
}

/// Replace each run of spaces next to `>` or `<`, and each other run by one space.
fn normalize_space(content: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(content.len());
    let mut space = false;
    for &byte in content {
        if is_space(byte) {
            space = true;
            continue;
        }
        if space && byte != b'<' && out.last() != Some(&b'>') {
            out.push(b' ');
        }
        space = false;
        out.push(byte);
    }
    if space && out.last() != Some(&b'>') {
        out.push(b' ');
    }
    out
}

fn child_key(child: &[u8]) -> Key {
    if let Some((element, length)) = start_tag(child) {
        let name = attribute(part(child, 0..length), "android:name");
        if !name.is_empty() {
            return Key::Named(element.to_vec(), name.to_vec());
        }
    }
    // Such as an `<intent-filter>`, which archives may indent differently.
    Key::Content(normalize_space(&remove_tool_attributes(child)))
}

/// Add `child` to the content of an element.
fn append_child(snippet: &mut Vec<u8>, child: &[u8]) {
    let Some((name, length)) = start_tag(snippet) else {
        return;
    };
    let close = [b"</", name, b">"].concat();
    if self_closing(part(snippet, 0..length)) {
        let head = trim_end_space(part(snippet, 0..length - 2));
        let new = [b">\n  ", child, b"\n", &close].concat();
        snippet.splice(head..length, new);
        return;
    }
    let Some(end) = snippet.rfind(&close) else {
        return;
    };
    let head = part(snippet, 0..end);
    let indent = head
        .rfind_byte(b'\n')
        .map(|newline| from(head, newline + 1))
        .filter(|rest| rest.iter().all(|byte| matches!(byte, b' ' | b'\t')))
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    let new = [b"  ", child, b"\n", &indent].concat();
    snippet.splice(end..end, new);
}

/// What is known about one declared element.
#[derive(Default)]
struct Element {
    /// The text that goes into the manifest, if the element is packaged.
    text: Option<Vec<u8>>,
    /// The text as the application manifest has it.
    original: Option<Vec<u8>>,
    /// The children of a component.
    children: BTreeSet<Key>,
    /// The component takes no more children.
    closed: bool,
}

#[derive(Default)]
struct Merger {
    elements: BTreeMap<Key, Element>,
    /// Components of the application manifest, in order.
    application_components: Vec<Key>,
    top_level: Vec<Key>,
    application: Vec<Key>,
}

impl Merger {
    /// Move the new children of `snippet` into the component declared as `key`.
    fn merge_children(&mut self, key: &Key, snippet: &[u8]) -> Result<(), ManifestError> {
        let Some(element) = self.elements.get_mut(key) else {
            return Ok(());
        };
        if element.closed {
            return Ok(());
        }
        let Some(target) = element.text.as_mut() else {
            return Ok(());
        };
        for range in child_elements(snippet)? {
            let child = part(snippet, range);
            let child_key = child_key(child);
            // A child marked for removal keeps those of the same name out.
            if !element.children.insert(child_key) {
                continue;
            }
            let tag = start_tag(child).map_or(&b""[..], |(_, length)| part(child, 0..length));
            if attribute(tag, "tools:node").starts_with(b"remove") {
                continue;
            }
            let child = remove_tool_attributes(&drop_removed_children(child)?);
            append_child(target, &child);
            if target.len() > OUTPUT_LIMIT {
                return Err(fail(633, "CPack APK: The manifest is too large."));
            }
        }
        Ok(())
    }

    /// Walk the mergeable elements of a manifest of `package`.
    ///
    /// With `collect`, the manifest is the application manifest. The result is
    /// its content without the removed elements. Without `collect`, the new
    /// elements are recorded for insertion into the application manifest.
    fn elements(
        &mut self,
        content: &[u8],
        package: &[u8],
        collect: bool,
    ) -> Result<Vec<u8>, ManifestError> {
        let mut kept = Vec::new();
        let mut copied = 0;
        let mut at = 0;
        while let Some(offset) = from(content, at).find_byte(b'<') {
            let start = at + offset;
            at = start + 1;
            let rest = from(content, start);
            let Some(length) = from(rest, 1)
                .iter()
                .position(|&byte| ends_name(byte) || byte == b'<')
            else {
                break;
            };
            let name = part(rest, 1..length + 1);
            if rest.get(length + 1) == Some(&b'<') {
                continue;
            }
            let component = COMPONENTS.contains(&name);
            let top_level = TOP_LEVEL.contains(&name);
            if !component && !top_level && !OTHER_APPLICATION.contains(&name) {
                continue;
            }
            kept.extend_from_slice(part(content, copied..start));
            let Some((_, tag_length)) = start_tag(rest) else {
                return Err(fail(
                    877,
                    format!(
                        "CPack APK: Unterminated <{}> in a manifest.",
                        name.as_bstr()
                    ),
                ));
            };
            let tag = part(rest, 0..tag_length);
            let length = if self_closing(tag) {
                tag_length
            } else {
                end_tag(rest, name).ok_or_else(|| {
                    fail(
                        887,
                        format!(
                            "CPack APK: No </{}> for '{}' in a manifest.",
                            name.as_bstr(),
                            tag.as_bstr()
                        ),
                    )
                })?
            };
            let full = part(rest, 0..length);
            at = start + length;
            copied = at;
            let snippet = drop_removed_children(full)?;

            let mut class = attribute(tag, "android:name").to_vec();
            // Component class names may be relative to the package.
            if component && !package.is_empty() {
                class = qualify(&class, package);
            }
            let node = attribute(tag, "tools:node");
            let removed = node.starts_with(b"remove");
            if collect {
                if removed {
                    drop_indentation(&mut kept);
                } else {
                    kept.extend_from_slice(&snippet);
                }
            }
            let named_component = component && !class.is_empty();
            let key = if class.is_empty() {
                Key::Content(snippet.clone())
            } else {
                Key::Named(name.to_vec(), class)
            };
            if self.elements.contains_key(&key) {
                // Components declared again, such as the `InitializationProvider`
                // of AndroidX Startup, contribute their children.
                if named_component && !collect && !removed {
                    self.merge_children(&key, full)?;
                }
                continue;
            }
            // An element marked for removal keeps those of the same name out.
            let mut element = Element::default();
            if named_component {
                // The children it declares or removes keep those of the same name out.
                element.children = child_elements(full)?
                    .into_iter()
                    .map(|range| child_key(part(full, range)))
                    .collect();
                element.closed = removed || node.starts_with(b"replace");
            }
            if removed {
                self.elements.insert(key, element);
                continue;
            }
            if collect {
                if named_component {
                    element.text = Some(snippet.clone());
                    element.original = Some(snippet);
                    self.application_components.push(key.clone());
                }
                self.elements.insert(key, element);
                continue;
            }
            // In the application manifest, relative class names would resolve
            // against the package of the application.
            let mut snippet = snippet;
            if component && !package.is_empty() {
                let mut new_tag = tag.to_vec();
                for name in [
                    "android:name",
                    "android:targetActivity",
                    "android:parentActivityName",
                ] {
                    let class = attribute(tag, name);
                    let qualified = qualify(class, package);
                    if qualified != class {
                        new_tag = set_tag_attribute(&new_tag, name, &qualified);
                    }
                }
                replace_first(&mut snippet, tag, &new_tag);
            }
            element.text = Some(remove_tool_attributes(&snippet));
            if top_level {
                self.top_level.push(key.clone());
            } else {
                self.application.push(key.clone());
            }
            self.elements.insert(key, element);
        }
        kept.extend_from_slice(from(content, copied));
        Ok(kept)
    }

    /// The recorded elements, one per line with `indent`.
    fn block(&self, keys: &[Key], indent: &str) -> Vec<u8> {
        let mut block = Vec::new();
        for text in keys
            .iter()
            .filter_map(|key| self.elements.get(key)?.text.as_ref())
        {
            block.extend_from_slice(indent.as_bytes());
            block.extend_from_slice(text);
            block.push(b'\n');
        }
        block
    }

    /// Write the merged elements into the application manifest.
    fn insert_into(&self, content: &mut Vec<u8>) -> Result<(), ManifestError> {
        for element in self
            .application_components
            .iter()
            .filter_map(|key| self.elements.get(key))
        {
            if let (Some(text), Some(original)) = (&element.text, &element.original)
                && text != original
            {
                replace_first(content, original, text);
            }
        }
        let top_level = self.block(&self.top_level, "  ");
        let application = self.block(&self.application, "    ");
        if !top_level.is_empty() {
            let marker = content
                .find_iter("<application")
                .find(|&at| content.get(at + 12).copied().is_some_and(ends_name));
            match marker {
                Some(at) => {
                    // Keep the indentation of `<application>` for the first element.
                    let text = [top_level.trim_ascii(), b"\n  "].concat();
                    content.splice(at..at, text);
                }
                None => insert_before(content, b"</manifest>", &top_level, true)?,
            }
        }
        if application.is_empty() {
            return Ok(());
        }
        match find_tag(content, b"application") {
            Some(range) => {
                if self_closing(part(content, range.clone())) {
                    let text = [b">\n", application.as_slice(), b"  </application>"].concat();
                    content.splice(range.end - 2..range.end, text);
                } else {
                    let text = [b"\n", application.as_slice(), b"  "].concat();
                    insert_before(content, b"</application>", &text, false)?;
                }
                Ok(())
            }
            None => {
                let text = [
                    b"  <application>\n",
                    application.as_slice(),
                    b"  </application>\n",
                ]
                .concat();
                insert_before(content, b"</manifest>", &text, true)
            }
        }
    }
}

fn package_of(content: &[u8]) -> &[u8] {
    find_tag(content, b"manifest").map_or(b"", |tag| attribute(part(content, tag), "package"))
}

/// Edit the application manifest and merge the manifests of the archives into it.
pub(super) fn process(
    application: &[u8],
    libraries: &[Vec<u8>],
    settings: &Settings,
) -> Result<Merged, ManifestError> {
    let mut placeholders = settings.placeholders.clone();
    let mut content = application.to_vec();
    apply_placeholders(&mut content, &placeholders)?;
    content = strip_comments(&content)?;
    if find_tag(&content, b"manifest").is_none() {
        return Err(fail(
            1006,
            format!(
                "CPack APK: '{}' holds no <manifest> element.",
                settings.display_path
            ),
        ));
    }
    // Manifests of Gradle projects leave the package to the build script.
    let package: Vec<u8> = match &settings.package {
        Some(package) => {
            set_manifest_attribute(&mut content, "manifest", "package", package)?;
            package.to_vec()
        }
        None => package_of(&content).to_vec(),
    };
    if package.is_empty() {
        return Err(fail(
            1020,
            format!(
                "CPack APK: The <manifest> of '{}' has no 'package' attribute.  Set CPACK_APK_PACKAGE to the package of the application.",
                settings.display_path
            ),
        ));
    }
    // Unless set explicitly, `${applicationId}` is the package, as with Gradle.
    if !placeholders
        .iter()
        .any(|entry| entry.starts_with(b"applicationId="))
    {
        let mut entry = BString::from("applicationId=");
        entry.extend_from_slice(&package);
        placeholders.push(entry);
        replace_all(&mut content, b"${applicationId}", &package)?;
    }

    let mut merger = Merger::default();
    content = merger.elements(&content, &package, true)?;
    let mut library_packages: Vec<BString> = Vec::new();
    for library in libraries {
        let mut library = library.clone();
        apply_placeholders(&mut library, &placeholders)?;
        let library = strip_comments(&library)?;
        let library_package = package_of(&library).to_vec();
        if !library_package.is_empty()
            && library_package != package
            && !library_packages
                .iter()
                .any(|known| known.as_slice() == library_package)
        {
            library_packages.push(library_package.clone().into());
        }
        merger.elements(&library, &library_package, false)?;
    }
    if !libraries.is_empty() {
        merger.insert_into(&mut content)?;
    }

    // `aapt2` only fills in the values that the manifest leaves out, so the
    // explicit ones are written into the manifest.
    for (value, element, name) in [
        (&settings.version_code, "manifest", "android:versionCode"),
        (&settings.version_name, "manifest", "android:versionName"),
        (&settings.min_sdk, "uses-sdk", "android:minSdkVersion"),
        (&settings.target_sdk, "uses-sdk", "android:targetSdkVersion"),
    ] {
        if let Some(value) = value {
            set_manifest_attribute(&mut content, element, name, value)?;
        }
    }
    let min_sdk = find_tag(&content, b"uses-sdk")
        .map(|tag| attribute(part(&content, tag), "android:minSdkVersion"))
        .filter(|value| !value.is_empty() && value.iter().all(u8::is_ascii_digit))
        .map(BString::from);
    Ok(Merged {
        content,
        min_sdk,
        library_packages,
    })
}

#[cfg(test)]
mod tests {
    use rcmake_base::{BString, ByteSlice};

    use super::{ManifestError, Merged, Settings, process};

    const APPLICATION: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    android:versionCode="5">
  <uses-sdk android:minSdkVersion="24" android:targetSdkVersion="34"/>
  <uses-permission android:name="android.permission.READ_PHONE_STATE"
      tools:node="remove"/>
  <application android:label="@string/app_name" android:hasCode="true">
    <meta-data android:name="self" android:value="${applicationId}.self"/>
    <meta-data android:name="flavor" android:value="${flavor}"/>
    <provider android:name="androidx.startup.InitializationProvider"
        android:authorities="${applicationId}.androidx-startup"
        tools:node="merge">
      <meta-data android:name="com.example.lib2.RemovedInitializer"
          tools:node="remove"/>
    </provider>
  </application>
</manifest>
"#;

    const LIBRARY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    package="com.example.lib">
  <uses-sdk android:minSdkVersion="21"/>
  <uses-permission android:name="android.permission.INTERNET"/>
  <uses-permission android:name="android.permission.READ_PHONE_STATE"/>
  <queries>
    <package android:name="com.example.other"/>
    <provider android:authorities="com.example.queried"/>
  </queries>
  <application>
    <service android:name=".LibService" android:label="1 > 0"
        android:exported="false"/>
    <activity android:name=".LibActivity"/>
    <activity-alias android:name="LibAlias"
        android:targetActivity=".LibActivity"/>
    <provider android:name="com.example.lib.LibProvider"
        android:authorities="${applicationId}.lib"
        tools:node="merge">
      <meta-data android:name="com.example.lib.key" android:value="value"/>
      <meta-data android:name="com.example.lib.RemovedKey"
          android:value="value" tools:node="remove"/>
    </provider>
    <provider android:name="androidx.startup.InitializationProvider"
        android:authorities="${applicationId}.androidx-startup"
        android:exported="false" tools:node="merge">
      <meta-data android:name="com.example.lib.Initializer"
          android:value="androidx.startup"/>
    </provider>
    <!-- <activity android:name=".Commented"/> -->
    <activity android:name=".Removed" tools:node="remove"/>
  </application>
</manifest>
"#;

    const LIBRARY2: &str = r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="com.example.lib2">
  <application>
    <provider android:name="com.example.lib.LibProvider"
        android:authorities="${applicationId}.lib">
      <meta-data android:name="com.example.lib.key" android:value="duplicate"/>
      <meta-data android:name="com.example.lib2.key" android:value="value2"/>
    </provider>
    <provider android:name="androidx.startup.InitializationProvider"
        android:authorities="${applicationId}.androidx-startup"
        android:exported="false" tools:node="merge">
      <meta-data android:name="com.example.lib2.Initializer"
          android:value="androidx.startup"/>
      <meta-data android:name="com.example.lib2.RemovedInitializer"
          android:value="androidx.startup"/>
    </provider>
  </application>
</manifest>
"#;

    fn settings() -> Settings {
        Settings {
            display_path: "/app/AndroidManifest.xml".into(),
            package: Some("com.example.app".into()),
            placeholders: vec!["flavor=test-flavor".into()],
            version_code: Some("42".into()),
            target_sdk: Some("35".into()),
            ..Settings::default()
        }
    }

    fn run(application: &str, libraries: &[&str], settings: &Settings) -> Merged {
        let libraries: Vec<Vec<u8>> = libraries
            .iter()
            .map(|library| library.as_bytes().to_vec())
            .collect();
        match process(application.as_bytes(), &libraries, settings) {
            Ok(merged) => merged,
            Err(error) => Merged {
                content: format!("{error:?}").into_bytes(),
                min_sdk: None,
                library_packages: Vec::new(),
            },
        }
    }

    fn failure(application: &str, libraries: &[&str], settings: &Settings) -> ManifestError {
        let libraries: Vec<Vec<u8>> = libraries
            .iter()
            .map(|library| library.as_bytes().to_vec())
            .collect();
        process(application.as_bytes(), &libraries, settings)
            .err()
            .unwrap_or_else(|| super::fail(0, "no error"))
    }

    /// The checks of the upstream `APKTestApp` test on the merged manifest.
    #[test]
    fn upstream_sample_manifests_merge() {
        let merged = run(APPLICATION, &[LIBRARY, LIBRARY2], &settings());
        let text = String::from_utf8_lossy(&merged.content).into_owned();
        for expected in [
            r#"package="com.example.app""#,
            r#"android:versionCode="42""#,
            r#"android:minSdkVersion="24""#,
            r#"android:targetSdkVersion="35""#,
            r#""android.permission.INTERNET""#,
            r#""com.example.lib.LibService""#,
            r#""1 > 0""#,
            r#""com.example.lib.LibAlias""#,
            r#"android:targetActivity="com.example.lib.LibActivity""#,
            r#""com.example.lib.LibProvider""#,
            r#""com.example.app.lib""#,
            r#""com.example.lib.key""#,
            r#""com.example.app.self""#,
            r#""test-flavor""#,
            r#""com.example.lib2.key""#,
            r#""com.example.lib.Initializer""#,
            r#""com.example.lib2.Initializer""#,
        ] {
            assert!(text.contains(expected), "lacks {expected}\n{text}");
        }
        for unexpected in [
            "Removed",
            "Commented",
            "READ_PHONE_STATE",
            "applicationId",
            "duplicate",
        ] {
            assert!(!text.contains(unexpected), "holds {unexpected}\n{text}");
        }
        for component in [
            "com.example.lib.LibProvider",
            "androidx.startup.InitializationProvider",
        ] {
            assert_eq!(text.matches(&format!("=\"{component}\"")).count(), 1);
        }
        let queries = text.find("<queries>");
        let queried = text.find("com.example.queried");
        let application = text.find("<application");
        assert!(
            queries.is_some() && queries < queried && queried < application,
            "{text}"
        );
        assert_eq!(merged.min_sdk, Some("24".into()));
        assert_eq!(
            merged.library_packages,
            [BString::from("com.example.lib"), "com.example.lib2".into()]
        );
    }

    #[test]
    fn merged_elements_have_the_gradle_free_layout() {
        let application = "<manifest package=\"a.b\">\n  <application/>\n</manifest>\n";
        let library = "<manifest package=\"c.d\">\n  <uses-permission android:name=\"p\"/>\n  <service android:name=\"S\" tools:x=\"y\"/>\n</manifest>\n";
        let merged = run(application, &[library], &Settings::default());
        assert_eq!(
            merged.content.as_bstr(),
            "<manifest package=\"a.b\">\n  <uses-permission android:name=\"p\"/>\n  <application>\n    <service android:name=\"c.d.S\"/>\n  </application>\n</manifest>\n"
        );
    }

    #[test]
    fn missing_uses_sdk_is_added_and_values_are_escaped() {
        let settings = Settings {
            package: Some("a.b".into()),
            version_name: Some("1<\"&>".into()),
            min_sdk: Some("26".into()),
            ..Settings::default()
        };
        let merged = run("<manifest>\n</manifest>\n", &[], &settings);
        assert_eq!(
            merged.content.as_bstr(),
            "<manifest android:versionName=\"1&lt;&quot;&amp;&gt;\" package=\"a.b\">\n  <uses-sdk android:minSdkVersion=\"26\"/>\n</manifest>\n"
        );
        assert_eq!(merged.min_sdk, Some("26".into()));
    }

    #[test]
    fn explicit_application_id_wins_over_the_package() {
        let settings = Settings {
            placeholders: vec!["applicationId=other.id".into()],
            ..Settings::default()
        };
        let merged = run(
            "<manifest package=\"a.b\" x=\"${applicationId}\"/>",
            &[],
            &settings,
        );
        assert_eq!(
            merged.content.as_bstr(),
            "<manifest package=\"a.b\" x=\"other.id\"/>"
        );
        assert_eq!(merged.min_sdk, None);
    }

    #[test]
    fn each_error_names_its_module_line() {
        let plain = Settings {
            display_path: "/m.xml".into(),
            ..Settings::default()
        };
        let with_placeholder = Settings {
            placeholders: vec!["broken".into()],
            ..Settings::default()
        };
        let app = "<manifest package=\"a.b\"><application></application></manifest>";
        for (error, line, text) in [
            (
                failure(app, &[], &with_placeholder),
                633,
                "CPack APK: CPACK_APK_MANIFEST_PLACEHOLDERS entry 'broken' is not of the form <name>=<value>.",
            ),
            (
                failure("<manifest><!-- x", &[], &plain),
                653,
                "CPack APK: Unterminated comment in a manifest.",
            ),
            (
                failure("<other/>", &[], &plain),
                1006,
                "CPack APK: '/m.xml' holds no <manifest> element.",
            ),
            (
                failure("<manifest></manifest>", &[], &plain),
                1020,
                "CPack APK: The <manifest> of '/m.xml' has no 'package' attribute.  Set CPACK_APK_PACKAGE to the package of the application.",
            ),
            (
                failure("<manifest package=\"a.b\"><activity ", &[], &plain),
                877,
                "CPack APK: Unterminated <activity> in a manifest.",
            ),
            (
                failure("<manifest package=\"a.b\"><activity>", &[], &plain),
                887,
                "CPack APK: No </activity> for '<activity>' in a manifest.",
            ),
            (
                failure(
                    "<manifest package=\"a.b\"><queries><x tools:node=\"remove\"></queries>",
                    &[],
                    &plain,
                ),
                715,
                "CPack APK: No </x> for '<x tools:node=\"remove\">' in a manifest.",
            ),
            (
                failure(
                    "<manifest package=\"a.b\"><activity android:name=\"A\"><x></activity></manifest>",
                    &[],
                    &plain,
                ),
                752,
                "CPack APK: No </x> for <x> in a manifest.",
            ),
            (
                failure(
                    "<manifest package=\"a.b\">",
                    &["<manifest><uses-feature android:name=\"f\"/></manifest>"],
                    &plain,
                ),
                574,
                "CPack APK: No '</manifest>' in the manifest.",
            ),
        ] {
            assert_eq!(error, super::fail(line, text));
        }
    }

    /// A tag with an open quote must not make each later scan read to the end.
    #[test]
    fn many_unterminated_tags_finish_quickly() {
        let mut manifest = String::from("<manifest package=\"a.b\">");
        manifest.push_str(&"<x a=\"".repeat(100_000));
        manifest.push_str("</manifest>");
        let merged = run(&manifest, &[], &Settings::default());
        assert_eq!(merged.content.len(), manifest.len());
    }
}
