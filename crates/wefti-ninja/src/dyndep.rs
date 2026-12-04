// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashSet;
use wefti_host::{Host, ReadRange};

use crate::eval::EvalString;
use crate::graph::{EdgeId, Manifest, NodeId};
use crate::lexer::{self, Word};
use crate::{NinjaError, invalid};

struct Change {
    edge: EdgeId,
    inputs: Vec<NodeId>,
    outputs: Vec<NodeId>,
    restat: bool,
}

pub(crate) fn load(
    graph: &mut Manifest,
    node: NodeId,
    required: &[EdgeId],
    host: &dyn Host,
) -> Result<(), NinjaError> {
    let path = graph.dir.join(graph.path(node));
    let data = host.read(
        &path,
        ReadRange::All {
            limit: lexer::MAX_FILE,
        },
    )?;
    let text = std::str::from_utf8(&data).map_err(|_| invalid("Dyndep file is not UTF-8"))?;
    apply(graph, node, required, text)
        .map_err(|error| invalid(format!("{}: {error}", path.display())))
}

fn apply(
    graph: &mut Manifest,
    file: NodeId,
    required: &[EdgeId],
    text: &str,
) -> Result<(), NinjaError> {
    let mut lines = lexer::lines(text).peekable();
    let version = lines
        .next()
        .ok_or_else(|| invalid("Missing Ninja dyndep version"))??;
    let (name, value) = lexer::assignment(&version.text)?;
    let mut parts = value.trim_end().split('.');
    let supported = parts.next() == Some("1")
        && parts.next().is_none_or(|minor| minor == "0")
        && parts.next().is_none_or(|patch| {
            !patch.is_empty() && patch.bytes().all(|byte| byte.is_ascii_digit())
        })
        && parts.next().is_none();
    if version.indented || name != "ninja_dyndep_version" || !supported {
        return Err(invalid("Expected ninja_dyndep_version = 1"));
    }
    let mut changes = Vec::new();
    let mut seen_edges = HashSet::new();
    let mut added_outputs = HashSet::new();
    while let Some(line) = lines.next() {
        let line = line?;
        let words = lexer::words(&line.text)?;
        let [Word::Text("build"), Word::Text(raw), tail @ ..] = words.as_slice() else {
            return Err(invalid("Expected a dyndep build statement"));
        };
        if line.indented {
            return Err(invalid("Unexpected indentation in dyndep file"));
        }
        let path = expand(graph, raw)?;
        let edge = graph
            .lookup(&path)
            .and_then(|node| graph.producer(node))
            .filter(|&id| {
                graph
                    .edges
                    .get(id)
                    .is_some_and(|edge| edge.dyndep == Some(file))
            })
            .ok_or_else(|| invalid(format!("Unexpected dyndep output '{path}'")))?;
        if !seen_edges.insert(edge) {
            return Err(invalid(format!("Duplicate dyndep edge for '{path}'")));
        }
        let mut tokens = tail.iter().peekable();
        let mut outputs = Vec::new();
        if tokens.next_if_eq(&&Word::Pipe).is_some() {
            while let Some(Word::Text(raw)) = tokens.peek() {
                let path = expand(graph, raw)?;
                let node = graph.intern(&path)?;
                if graph.producer(node).is_some() || !added_outputs.insert(node) {
                    return Err(invalid(format!("Multiple rules generate '{path}'")));
                }
                outputs.push(node);
                tokens.next();
            }
        }
        if tokens.next() != Some(&Word::Colon) || tokens.next() != Some(&Word::Text("dyndep")) {
            return Err(invalid("Expected ': dyndep'"));
        }
        let mut inputs = Vec::new();
        if let Some(token) = tokens.next() {
            if *token != Word::Pipe {
                return Err(invalid("Dyndep inputs must be implicit"));
            }
            for token in tokens {
                let Word::Text(raw) = token else {
                    return Err(invalid("Expected a dyndep input path"));
                };
                let path = expand(graph, raw)?;
                inputs.push(graph.intern(&path)?);
            }
        }
        let mut restat = false;
        if lines
            .peek()
            .is_some_and(|line| line.as_ref().is_ok_and(|line| line.indented))
        {
            let binding = lines
                .next()
                .ok_or_else(|| invalid("Missing restat binding"))??;
            let (key, value) = lexer::assignment(&binding.text)?;
            if key != "restat" || value.trim_end() != "1" {
                return Err(invalid("Expected restat = 1 in dyndep file"));
            }
            restat = true;
        }
        graph.account(inputs.len() + outputs.len())?;
        changes.push(Change {
            edge,
            inputs,
            outputs,
            restat,
        });
    }
    if required.iter().any(|edge| !seen_edges.contains(edge)) {
        return Err(invalid(
            "Dyndep file omits a build statement for an edge that uses it",
        ));
    }
    for change in changes {
        for &output in &change.outputs {
            graph.attach(output, change.edge)?;
        }
        let edge = graph
            .edges
            .get_mut(change.edge)
            .ok_or_else(|| invalid("Unknown dyndep edge"))?;
        edge.implicit_in.extend(change.inputs);
        edge.implicit_out.extend(change.outputs);
        edge.dynamic_restat |= change.restat;
    }
    Ok(())
}

fn expand(graph: &Manifest, raw: &str) -> Result<String, NinjaError> {
    let value = EvalString::parse(raw)?;
    value.in_file(graph, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_manifest;
    use std::path::Path;
    use wefti_host::PureHost;

    #[test]
    fn accepts_version_one_with_minor_zero_and_rejects_newer_minors() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.seed_file(Path::new("/b/build.ninja"), b"build all: phony\n")?;
        let mut graph = parse_manifest(Path::new("/b"), None, &host)?;
        let node = graph.intern("deps.dd")?;
        for version in ["1", "1.0", "1.0.0"] {
            apply(
                &mut graph,
                node,
                &[],
                &format!("ninja_dyndep_version = {version}\n"),
            )?;
        }
        assert!(apply(&mut graph, node, &[], "ninja_dyndep_version = 1.1\n").is_err());
        Ok(())
    }

    #[test]
    fn applies_inputs_outputs_and_restat() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.seed_file(
            Path::new("/b/build.ninja"),
            b"rule r\n  command = cc\nbuild a.o: r a.cc || a.dd\n  dyndep = a.dd\n",
        )?;
        let mut graph = parse_manifest(Path::new("/b"), None, &host)?;
        let file = graph
            .lookup("a.dd")
            .ok_or_else(|| invalid("No dyndep node"))?;
        assert!(apply(&mut graph, file, &[0], "ninja_dyndep_version = 1\n").is_err());
        apply(
            &mut graph,
            file,
            &[0],
            "ninja_dyndep_version = 1\nbuild a.o | a.mod: dyndep | b.mod\n  restat = 1\n",
        )?;
        assert!(graph.edges[0].dynamic_restat);
        assert_eq!(
            graph.lookup("a.mod").and_then(|id| graph.producer(id)),
            Some(0)
        );
        assert_eq!(graph.path(graph.edges[0].implicit_in[0]), "b.mod");
        Ok(())
    }
}
