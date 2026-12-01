//! Build backtrace graphs for directory and target replies.

use std::collections::HashMap;

use wefti_base::BString;
use wefti_diag::{Backtrace, Frame, FrameKind};
use wefti_model::BT;

use super::super::{Members, Object, UInt, Value, array, members, object, relative, strings};
use super::number;

/// Line field of a `backtraceGraph` node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum NodeLine {
    /// File-only node: the reply has no `line` member.
    None,
    /// Command at a source line.
    At(u32),
    /// Placeholder line (`-1`) that CMake pushes before it runs the deferred calls of a directory.
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BacktraceNode {
    file: usize,
    line: NodeLine,
    command: Option<usize>,
    parent: Option<usize>,
}

/// Identity of a `backtraceGraph` node.
///
/// CMake keys nodes by the address of the `cmListFileContext` stack entry. Each
/// command call has its own entry, so two calls with equal file, line, command,
/// and caller are different nodes (for example one `install()` line that a
/// `foreach()` loop runs three times). A frame without a line and a command only
/// names a listfile; it is equal to all other frames of that file and caller.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NodeKey {
    Call(u64),
    File(BacktraceNode),
}

pub(super) struct Backtraces<'a> {
    source: &'a [u8],
    files: Vec<BString>,
    file_indexes: HashMap<BString, usize>,
    raw_file_indexes: HashMap<BString, usize>,
    commands: Vec<BString>,
    command_indexes: HashMap<BString, usize>,
    nodes: Vec<BacktraceNode>,
    node_indexes: HashMap<NodeKey, usize>,
}

impl<'a> Backtraces<'a> {
    pub(super) fn new(source: &'a [u8]) -> Self {
        Self {
            source,
            files: Vec::new(),
            file_indexes: HashMap::new(),
            raw_file_indexes: HashMap::new(),
            commands: Vec::new(),
            command_indexes: HashMap::new(),
            nodes: Vec::new(),
            node_indexes: HashMap::new(),
        }
    }

    pub(super) fn add(&mut self, trace: &Backtrace) -> Option<usize> {
        let mut iter = trace.frame_nodes();
        self.add_iter(&mut iter)
    }

    fn intern_raw_file(&mut self, raw: &[u8]) -> usize {
        if let Some(&index) = self.raw_file_indexes.get(raw) {
            return index;
        }
        let rel = relative(raw, self.source);
        let index = intern(&mut self.files, &mut self.file_indexes, rel);
        self.raw_file_indexes.insert(BString::from(raw), index);
        index
    }

    fn add_iter<'f>(
        &mut self,
        frames: &mut impl Iterator<Item = (u64, &'f Frame)>,
    ) -> Option<usize> {
        let (id, top) = frames.next()?;
        let deferred = top.kind == FrameKind::Deferred
            && top.line == 0
            && top.name.as_deref().is_none_or(<[u8]>::is_empty);
        let line = if deferred {
            NodeLine::Deferred
        } else if top.line == 0 {
            NodeLine::None
        } else {
            NodeLine::At(top.line)
        };
        let key = (line != NodeLine::None
            || top.name.as_deref().is_some_and(|name| !name.is_empty()))
        .then_some(NodeKey::Call(id));
        if let Some(&index) = key.as_ref().and_then(|key| self.node_indexes.get(key)) {
            return Some(index);
        }
        let file = self.intern_raw_file(&top.file);
        let command = top
            .name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| intern_slice(&mut self.commands, &mut self.command_indexes, name));
        let parent = if let Some(parent) = self.add_iter(frames) {
            Some(parent)
        } else if line != NodeLine::None {
            let sentinel = BacktraceNode {
                file,
                line: NodeLine::None,
                command: None,
                parent: None,
            };
            Some(self.node(NodeKey::File(sentinel), sentinel))
        } else {
            None
        };
        let node = BacktraceNode {
            file,
            line,
            command,
            parent,
        };
        Some(self.node(key.unwrap_or(NodeKey::File(node)), node))
    }

    /// Return the index of `key`, and append `node` (after its parents) if it is new.
    fn node(&mut self, key: NodeKey, node: BacktraceNode) -> usize {
        *self.node_indexes.entry(key).or_insert_with(|| {
            let index = self.nodes.len();
            self.nodes.push(node);
            index
        })
    }

    pub(super) fn tag(&mut self, body: &mut Members, trace: &Backtrace) {
        if let Some(index) = self.add(trace) {
            body.insert("backtrace".into(), number(index));
        }
    }

    pub(super) fn tagged_value(&mut self, body: &mut Members, key: &str, item: &BT<BString>) {
        body.insert(key.into(), Value::string(item.value.clone()));
        self.tag(body, &item.backtrace);
    }

    pub(super) fn into_json(self) -> Value {
        let nodes = self.nodes.into_iter().map(|node| {
            let mut body = members([("file", number(node.file))]);
            match node.line {
                NodeLine::None => {}
                NodeLine::At(line) => {
                    body.insert("line".into(), UInt(line.into()));
                }
                NodeLine::Deferred => {
                    body.insert("line".into(), Value::Int(-1));
                }
            }
            if let Some(command) = node.command {
                body.insert("command".into(), number(command));
            }
            if let Some(parent) = node.parent {
                body.insert("parent".into(), number(parent));
            }
            Object(body)
        });
        object([
            ("files", strings(&self.files)),
            ("commands", strings(&self.commands)),
            ("nodes", array(nodes)),
        ])
    }
}

fn intern(
    values: &mut Vec<BString>,
    indexes: &mut HashMap<BString, usize>,
    value: BString,
) -> usize {
    if let Some(&index) = indexes.get(&value) {
        return index;
    }
    let index = values.len();
    values.push(value.clone());
    indexes.insert(value, index);
    index
}

fn intern_slice(
    values: &mut Vec<BString>,
    indexes: &mut HashMap<BString, usize>,
    value: &[u8],
) -> usize {
    if let Some(&index) = indexes.get(value) {
        return index;
    }
    let index = values.len();
    let owned = BString::from(value);
    values.push(owned.clone());
    indexes.insert(owned, index);
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_frame(file: &[u8], line: u32, name: &[u8]) -> Frame {
        Frame {
            file: file.into(),
            line,
            name: Some(name.into()),
            kind: FrameKind::Command,
        }
    }

    #[test]
    fn deduplicates_reused_call_instances_and_file_nodes_while_preserving_distinct_calls() {
        let mut graph = Backtraces::new(b"/src");
        let shared = Backtrace::default().push(command_frame(
            b"/src/CMakeLists.txt",
            43,
            b"target_include_directories",
        ));
        let first = graph.add(&shared);
        let second = graph.add(&shared);
        assert_eq!(first, Some(1));
        assert_eq!(second, Some(1));

        // A distinct call instance at the same file/line/command (e.g. a second foreach()
        // iteration) gets its own node sharing the same file-only parent sentinel, matching
        // CMake's `BacktraceData::NodeMap` keyed by `cmListFileContext const*`.
        let distinct = Backtrace::default().push(command_frame(
            b"/src/CMakeLists.txt",
            43,
            b"target_include_directories",
        ));
        let third = graph.add(&distinct);
        assert_eq!(third, Some(2));

        let file_only = Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line: 0,
            name: None,
            kind: FrameKind::Command,
        });
        assert_eq!(graph.add(&file_only), Some(0));
        assert_eq!(graph.add(&file_only), Some(0));
        assert_eq!(graph.nodes.len(), 3);
    }

    #[test]
    fn deferred_call_chain_has_a_minus_one_line_node_under_the_file_node() {
        let mut graph = Backtraces::new(b"/src");
        let deferred = Backtrace::default()
            .push(Frame {
                file: b"/src/CMakeLists.txt".as_slice().into(),
                line: 0,
                name: None,
                kind: FrameKind::Deferred,
            })
            .push(command_frame(
                b"/src/CMakeLists.txt",
                8,
                b"target_compile_options",
            ));
        assert_eq!(graph.add(&deferred), Some(2));
        let json = graph.into_json();
        let nodes = json
            .get("nodes")
            .and_then(Value::as_array)
            .unwrap_or_default();
        let lines: Vec<Option<Value>> =
            nodes.iter().map(|node| node.get("line").cloned()).collect();
        assert_eq!(
            lines,
            vec![None, Some(Value::Int(-1)), Some(Value::UInt(8))]
        );
    }

    #[test]
    fn deferred_frame_with_a_name_stays_an_ordinary_call() {
        let mut graph = Backtraces::new(b"/src");
        let frame = Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line: 0,
            name: Some(b"fin".as_slice().into()),
            kind: FrameKind::Deferred,
        });
        assert_eq!(graph.add(&frame), Some(0));
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].line, NodeLine::None);
    }
}
