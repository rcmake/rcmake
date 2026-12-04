//! Ninja file syntax and POSIX shell arguments.

use wefti_base::{BString, shell::quote_always};

use crate::stream::Spill;

/// Ninja manifest text. The buffer holds the text that is not yet written. A
/// streaming manifest sends the buffer to a writer at each [`Ninja::spill`] point.
#[derive(Default)]
pub(crate) struct Ninja(pub(crate) Vec<u8>, Option<Spill>, usize);

#[derive(Default)]
pub(crate) struct Edge<'a> {
    pub(crate) outputs: &'a [BString],
    pub(crate) implicit_outputs: &'a [BString],
    pub(crate) inputs: &'a [BString],
    pub(crate) implicit_inputs: &'a [BString],
    pub(crate) order_only: &'a [&'a BString],
}

impl Ninja {
    /// Return an in-memory manifest that starts with `bytes`.
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes, None, 0)
    }

    /// Return an empty manifest that sends its text through `spill`.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn streaming(spill: Spill) -> Self {
        Self(
            Vec::with_capacity(spill_capacity(spill.threshold())),
            Some(spill),
            0,
        )
    }

    /// Send the buffer to the writer when it is full. Call this only between edges.
    /// Code that keeps an offset into the buffer must not call it before it uses
    /// the offset.
    pub(crate) fn spill(&mut self) {
        if let Some(spill) = &mut self.1
            && self.0.len() >= spill.threshold()
        {
            let next = spill.empty_buffer(spill_capacity(spill.threshold()));
            self.2 = self.2.saturating_add(self.0.len());
            spill.send(std::mem::replace(&mut self.0, next));
        }
    }

    /// Return the byte offset of the current end of the manifest.
    pub(crate) fn position(&self) -> usize {
        self.2.saturating_add(self.0.len())
    }

    /// Send the remaining text and close the stream. Return `true` if a chunk was lost.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn finish_stream(mut self) -> bool {
        let Some(mut spill) = self.1.take() else {
            return false;
        };
        if !self.0.is_empty() {
            spill.send(std::mem::take(&mut self.0));
        }
        spill.lost()
    }

    pub(crate) fn edge(&mut self, rule: &[u8], edge: Edge<'_>) {
        self.0.extend_from_slice(b"build");
        self.paths(b"", edge.outputs);
        self.paths(b" |", edge.implicit_outputs);
        self.0.extend_from_slice(b": ");
        self.0.extend_from_slice(rule);
        self.paths(b"", edge.inputs);
        self.paths(b" |", edge.implicit_inputs);
        self.paths(b" ||", edge.order_only.iter().copied());
        self.0.push(b'\n');
    }

    pub(crate) fn phony(&mut self, output: &BString, inputs: &[BString]) {
        self.edge(
            b"phony",
            Edge {
                outputs: std::slice::from_ref(output),
                inputs,
                ..Edge::default()
            },
        );
    }

    pub(crate) fn include(&mut self, path: &[u8]) {
        self.0.extend_from_slice(b"include ");
        self.path(path);
        self.0.push(b'\n');
    }

    pub(crate) fn binding(&mut self, key: &[u8], value: &[u8]) {
        self.0.extend_from_slice(b"  ");
        self.global_binding(key, value);
    }

    pub(crate) fn global_binding(&mut self, key: &[u8], value: &[u8]) {
        self.0.extend_from_slice(key);
        self.0.extend_from_slice(b" = ");
        for (index, &byte) in value.iter().enumerate() {
            if matches!(byte, b'$' | b'\n') || byte == b' ' && index == 0 {
                self.0.push(b'$');
            }
            self.0.push(byte);
        }
        self.0.push(b'\n');
    }

    fn paths<'a>(&mut self, separator: &[u8], paths: impl IntoIterator<Item = &'a BString>) {
        let mut paths = paths.into_iter();
        let Some(first) = paths.next() else { return };
        self.0.extend_from_slice(separator);
        for path in std::iter::once(first).chain(paths) {
            self.0.push(b' ');
            self.path(path);
        }
    }

    pub(crate) fn path(&mut self, value: &[u8]) {
        for &byte in value {
            match byte {
                b'$' | b' ' | b':' | b'\n' => self.0.extend_from_slice(&[b'$', byte]),
                b'|' => self.0.extend_from_slice(b"${ninja_pipe}"),
                _ => self.0.push(byte),
            }
        }
    }
}

/// Leave space for the edge that crosses the threshold.
fn spill_capacity(threshold: usize) -> usize {
    threshold
        .saturating_add(threshold / 4)
        .min(crate::stream::SPILL_BYTES * 2)
}

pub(crate) fn shell_word(word: &[u8], out: &mut Vec<u8>) {
    if !word.is_empty()
        && word
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_+-./:=@".contains(byte))
    {
        out.extend_from_slice(word);
        return;
    }

    out.extend_from_slice(&quote_always(word));
}

impl Ninja {
    /// Bind an invocation using the graph command dialect and build directory.
    pub(crate) fn invocation(
        &mut self,
        graph: &crate::graph::Graph<'_>,
        invocation: &wefti_resolve::Invocation,
    ) {
        self.binding(
            b"COMMAND",
            &graph.command_line(std::slice::from_ref(invocation), false),
        );
    }
}
