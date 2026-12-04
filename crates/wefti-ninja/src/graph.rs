// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use crate::eval::EvalString;
use crate::{NinjaError, invalid};

pub(crate) type NodeId = u32;
pub(crate) type EdgeId = usize;
pub(crate) const MAX_NODES: usize = 500_000;
const MAX_EDGES: usize = 250_000;
const MAX_REFERENCES: usize = 2_000_000;
const MAX_EXPANDED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Default)]
pub(crate) struct Scope {
    pub(crate) parent: Option<usize>,
    pub(crate) vars: BTreeMap<String, String>,
    pub(crate) rules: BTreeMap<String, usize>,
}

#[derive(Debug)]
pub(crate) struct Rule {
    pub(crate) name: String,
    pub(crate) vars: BTreeMap<String, EvalString>,
}

#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) path: String,
    pub(crate) windows_spelling: Option<String>,
    pub(crate) producer: Option<EdgeId>,
}

#[derive(Debug)]
pub(crate) struct Pool {
    pub(crate) name: String,
    pub(crate) depth: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Edge {
    pub(crate) rule: Option<usize>,
    pub(crate) scope: usize,
    pub(crate) vars: BTreeMap<String, String>,
    pub(crate) explicit_out: Vec<NodeId>,
    pub(crate) implicit_out: Vec<NodeId>,
    pub(crate) explicit_in: Vec<NodeId>,
    pub(crate) implicit_in: Vec<NodeId>,
    pub(crate) order_only: Vec<NodeId>,
    pub(crate) validations: Vec<NodeId>,
    pub(crate) dyndep: Option<NodeId>,
    pub(crate) dynamic_restat: bool,
    pub(crate) pool: Option<usize>,
}

impl Edge {
    pub(crate) fn outputs(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.explicit_out.iter().chain(&self.implicit_out).copied()
    }

    pub(crate) fn inputs(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.explicit_in.iter().chain(&self.implicit_in).copied()
    }
}

/// A parsed Ninja manifest with interned paths and scoped rules.
#[derive(Debug)]
pub struct Manifest {
    pub(crate) dir: PathBuf,
    pub(crate) file: String,
    pub(crate) builddir: PathBuf,
    pub(crate) windows: bool,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) rules: Vec<Rule>,
    pub(crate) edges: Vec<Edge>,
    pub(crate) nodes: Vec<Node>,
    ids: HashMap<String, NodeId>,
    pub(crate) pools: Vec<Pool>,
    pub(crate) pool_ids: HashMap<String, usize>,
    pub(crate) defaults: Vec<NodeId>,
    references: usize,
    expanded_bytes: usize,
}

impl Manifest {
    pub(crate) fn new(dir: PathBuf, file: String, windows: bool) -> Self {
        Self {
            builddir: dir.clone(),
            dir,
            file,
            windows,
            scopes: vec![Scope::default()],
            rules: Vec::new(),
            edges: Vec::new(),
            nodes: Vec::new(),
            ids: HashMap::new(),
            pools: vec![Pool {
                name: "console".into(),
                depth: 1,
            }],
            pool_ids: HashMap::from([("console".into(), 0)]),
            defaults: Vec::new(),
            references: 0,
            expanded_bytes: 0,
        }
    }

    /// Return the number of build statements.
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Return the paths that explicit default statements select.
    pub fn default_targets(&self) -> impl Iterator<Item = &str> {
        self.defaults.iter().map(|&node| self.path(node))
    }

    pub(crate) fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id as usize)
    }

    pub(crate) fn path(&self, id: NodeId) -> &str {
        self.node(id).map_or("", |node| &node.path)
    }

    pub(crate) fn command_path(&self, id: NodeId) -> &str {
        self.node(id).map_or("", |node| {
            node.windows_spelling.as_deref().unwrap_or(&node.path)
        })
    }

    pub(crate) fn producer(&self, id: NodeId) -> Option<EdgeId> {
        self.node(id)?.producer
    }

    pub(crate) fn lookup(&self, path: &str) -> Option<NodeId> {
        self.ids.get(&normalize(path, self.windows)).copied()
    }

    pub(crate) fn intern(&mut self, raw: &str) -> Result<NodeId, NinjaError> {
        let path = normalize(raw, self.windows);
        if path.is_empty()
            || path
                .bytes()
                .any(|byte| matches!(byte, 0 | b'\n' | b'\r' | b'\t'))
        {
            return Err(invalid("Invalid Ninja path"));
        }
        if let Some(&id) = self.ids.get(&path) {
            return Ok(id);
        }
        if self.nodes.len() >= MAX_NODES {
            return Err(invalid("Ninja node limit exceeded"));
        }
        let windows_spelling = (self.windows
            && raw.contains('\\')
            && raw
                .bytes()
                .map(|byte| if byte == b'\\' { b'/' } else { byte })
                .eq(path.bytes()))
        .then(|| raw.to_owned());
        self.account_bytes(path.len() + windows_spelling.as_ref().map_or(0, String::len))?;
        let id = self.nodes.len() as NodeId;
        self.ids.insert(path.clone(), id);
        self.nodes.push(Node {
            path,
            windows_spelling,
            producer: None,
        });
        Ok(id)
    }

    pub(crate) fn account_bytes(&mut self, count: usize) -> Result<(), NinjaError> {
        self.expanded_bytes = self.expanded_bytes.saturating_add(count);
        if self.expanded_bytes > MAX_EXPANDED_BYTES {
            return Err(invalid("Ninja graph text exceeds the size limit"));
        }
        Ok(())
    }

    pub(crate) fn account(&mut self, count: usize) -> Result<(), NinjaError> {
        self.references = self.references.saturating_add(count);
        if self.references > MAX_REFERENCES {
            return Err(invalid("Ninja graph reference limit exceeded"));
        }
        Ok(())
    }

    pub(crate) fn add_edge(&mut self, edge: Edge) -> Result<(), NinjaError> {
        if self.edges.len() >= MAX_EDGES {
            return Err(invalid("Ninja edge limit exceeded"));
        }
        let outputs = edge.outputs().collect::<Vec<_>>();
        self.account(
            outputs.len() + edge.inputs().count() + edge.order_only.len() + edge.validations.len(),
        )?;
        let id = self.edges.len();
        for output in outputs {
            self.attach(output, id)?;
        }
        self.edges.push(edge);
        Ok(())
    }

    pub(crate) fn attach(&mut self, node: NodeId, edge: EdgeId) -> Result<(), NinjaError> {
        let node = self
            .nodes
            .get_mut(node as usize)
            .ok_or_else(|| invalid("Unknown output node"))?;
        if node.producer.is_some() {
            return Err(invalid(format!("Multiple rules generate '{}'", node.path)));
        }
        node.producer = Some(edge);
        Ok(())
    }

    pub(crate) fn roots(&self) -> Vec<NodeId> {
        if !self.defaults.is_empty() {
            return self.defaults.clone();
        }
        self.root_nodes()
    }

    pub(crate) fn root_nodes(&self) -> Vec<NodeId> {
        let consumed = self
            .edges
            .iter()
            .flat_map(|edge| edge.inputs().chain(edge.order_only.iter().copied()))
            .collect::<HashSet<_>>();
        self.edges
            .iter()
            .flat_map(Edge::outputs)
            .filter(|id| !consumed.contains(id))
            .collect()
    }

    pub(crate) fn rule_name(&self, edge: &Edge) -> &str {
        edge.rule
            .and_then(|id| self.rules.get(id))
            .map_or("phony", |rule| &rule.name)
    }
}

pub(crate) fn normalize(path: &str, windows: bool) -> String {
    if path.is_empty() {
        return String::new();
    }
    let windows_path;
    let path = if windows {
        windows_path = path.replace('\\', "/");
        &windows_path
    } else {
        path
    };
    let mut prefix = "";
    let mut tail = path;
    if windows && path.as_bytes().get(1) == Some(&b':') {
        (prefix, tail) = path.split_at(2);
    }
    let root = if windows && tail.starts_with("//") {
        "//"
    } else if tail.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut parts = Vec::new();
    for part in tail.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if !root.is_empty() => {}
            _ => parts.push(part),
        }
    }
    if prefix.is_empty() && root.is_empty() && parts.is_empty() {
        return ".".into();
    }
    format!("{prefix}{root}{}", parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_interned_and_producers_are_unique() -> Result<(), NinjaError> {
        let mut graph = Manifest::new("/build".into(), "build.ninja".into(), true);
        let id = graph.intern("./src\\../a.o")?;
        assert_eq!(id, graph.intern("a.o")?);
        graph.attach(id, 1)?;
        assert!(graph.attach(id, 2).is_err());
        assert_eq!(normalize("C:\\dir\\..\\x", true), "C:/x");
        Ok(())
    }
}
