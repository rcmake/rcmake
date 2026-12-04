// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::path::Path;
use wefti_host::{Host, ReadRange};

use crate::eval::EvalString;
use crate::graph::{Edge, Manifest, Pool, Rule, Scope, normalize};
use crate::lexer::{self, Line, Word};
use crate::{NINJA_COMPAT_VERSION, NinjaError, invalid};

const MAX_TOTAL_FILES: usize = 4096;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_INCLUDE_DEPTH: usize = 64;

const RULE_KEYS: &[&str] = &[
    "command",
    "description",
    "depfile",
    "deps",
    "msvc_deps_prefix",
    "dyndep",
    "generator",
    "restat",
    "rspfile",
    "rspfile_content",
    "pool",
];

/// Read a Ninja manifest and its includes through the host.
///
/// Relative manifest and include paths resolve from the build directory.
/// This function parses the graph without running any commands.
///
/// # Errors
///
/// Returns an error if a file cannot be read or a statement is invalid.
pub fn parse_manifest(
    dir: &Path,
    manifest: Option<&Path>,
    host: &dyn Host,
) -> Result<Manifest, NinjaError> {
    let dir = host.initial_cwd().join(dir);
    let file = manifest
        .unwrap_or_else(|| Path::new("build.ninja"))
        .to_str()
        .ok_or_else(|| invalid("The manifest path is not UTF-8"))?;
    let windows = host.system().sysname.as_slice() == b"Windows";
    let file = normalize(file, windows);
    let mut parser = Parser {
        graph: Manifest::new(dir, file.clone(), windows),
        host,
        stack: Vec::new(),
        files: 0,
        bytes: 0,
    };
    parser.file(&file, 0)?;
    let builddir = parser.graph.file_binding(0, "builddir");
    parser.graph.builddir = parser.graph.dir.join(builddir);
    for id in 0..parser.graph.edges.len() {
        let edge = parser
            .graph
            .edges
            .get(id)
            .ok_or_else(|| invalid("Unknown edge"))?;
        let dyndep = parser.graph.binding(edge, "dyndep", false)?;
        if !dyndep.is_empty() {
            let node = parser
                .graph
                .lookup(&dyndep)
                .filter(|node| {
                    edge.inputs()
                        .chain(edge.order_only.iter().copied())
                        .any(|input| input == *node)
                })
                .ok_or_else(|| invalid(format!("Dyndep file '{dyndep}' is not an input")))?;
            if let Some(edge) = parser.graph.edges.get_mut(id) {
                edge.dyndep = Some(node);
            }
        }
    }
    Ok(parser.graph)
}

struct Parser<'a> {
    graph: Manifest,
    host: &'a dyn Host,
    stack: Vec<String>,
    files: usize,
    bytes: usize,
}

impl Parser<'_> {
    fn file(&mut self, path: &str, scope: usize) -> Result<(), NinjaError> {
        if self.stack.len() >= MAX_INCLUDE_DEPTH || self.files >= MAX_TOTAL_FILES {
            return Err(invalid("Manifest include limit exceeded"));
        }
        let path = normalize(path, self.graph.windows);
        if self.stack.contains(&path) {
            return Err(invalid(format!("Recursive manifest include '{path}'")));
        }
        let limit = lexer::MAX_FILE.min(MAX_TOTAL_BYTES.saturating_sub(self.bytes) as u64);
        let data = self
            .host
            .read(&self.graph.dir.join(&path), ReadRange::All { limit })?;
        self.files += 1;
        self.bytes += data.len();
        let text = std::str::from_utf8(&data)
            .map_err(|_| invalid(format!("Manifest '{path}' is not UTF-8")))?;
        if text.contains('\0') {
            return Err(invalid(format!("Manifest '{path}' contains a null byte")));
        }
        self.stack.push(path.clone());
        let result = self.parse_lines(text, scope, &path);
        self.stack.pop();
        result
    }

    fn parse_lines(&mut self, input: &str, scope: usize, path: &str) -> Result<(), NinjaError> {
        let mut lines = lexer::lines(input).peekable();
        while let Some(line) = lines.next() {
            let Line {
                number,
                indented,
                text,
            } = line?;
            let result = (|| {
                if indented {
                    return Err(invalid("Unexpected indentation"));
                }
                let (directive, rest) = text.split_once(' ').unwrap_or((&text, ""));
                if matches!(directive, "rule" | "pool" | "build") {
                    let mut bindings = BTreeMap::new();
                    while lines
                        .peek()
                        .is_some_and(|line| line.as_ref().is_ok_and(|line| line.indented))
                    {
                        let line = lines.next().ok_or_else(|| invalid("Missing binding"))??;
                        let (key, value) = lexer::assignment(&line.text)?;
                        bindings.insert(key.to_owned(), EvalString::parse(value)?);
                    }
                    return self.block(scope, directive, rest.trim_matches(' '), bindings);
                }
                match directive {
                    "include" | "subninja" => {
                        let words = lexer::words(rest)?;
                        let [Word::Text(raw)] = words.as_slice() else {
                            return Err(invalid("Expected one manifest path"));
                        };
                        let file = self.expand(scope, raw)?;
                        if file.is_empty() {
                            return Err(invalid("Empty manifest path"));
                        }
                        let child = if directive == "subninja" {
                            let id = self.graph.scopes.len();
                            self.graph.scopes.push(Scope {
                                parent: Some(scope),
                                ..Scope::default()
                            });
                            id
                        } else {
                            scope
                        };
                        self.file(&file, child)?;
                    }
                    "default" => {
                        let paths = lexer::words(rest)?;
                        if paths.is_empty() {
                            return Err(invalid("Expected a default target"));
                        }
                        self.graph.account(paths.len())?;
                        for word in paths {
                            let Word::Text(raw) = word else {
                                return Err(invalid("Expected a default target path"));
                            };
                            let path = self.expand(scope, raw)?;
                            let node = self.graph.lookup(&path).ok_or_else(|| {
                                invalid(format!("Unknown default target '{path}'"))
                            })?;
                            self.graph.defaults.push(node);
                        }
                    }
                    _ => {
                        let (name, raw) = lexer::assignment(&text)?;
                        let value = self.expand(scope, raw)?;
                        self.graph.account_bytes(value.len())?;
                        if name == "ninja_required_version" {
                            check_version(&value)?;
                        }
                        self.scope_mut(scope)?.vars.insert(name.into(), value);
                    }
                }
                Ok(())
            })();
            result.map_err(|error| invalid(format!("{path}:{number}: {error}")))?;
        }
        Ok(())
    }

    fn scope_mut(&mut self, scope: usize) -> Result<&mut Scope, NinjaError> {
        self.graph
            .scopes
            .get_mut(scope)
            .ok_or_else(|| invalid("Unknown manifest scope"))
    }

    fn expand(&self, scope: usize, text: &str) -> Result<String, NinjaError> {
        EvalString::parse(text)?.in_file(&self.graph, scope)
    }

    fn block(
        &mut self,
        scope: usize,
        directive: &str,
        head: &str,
        vars: BTreeMap<String, EvalString>,
    ) -> Result<(), NinjaError> {
        match directive {
            "rule" => {
                check_name(head)?;
                if head == "phony" || self.scope_mut(scope)?.rules.contains_key(head) {
                    return Err(invalid(format!("Duplicate rule '{head}'")));
                }
                if let Some(key) = vars.keys().find(|key| !RULE_KEYS.contains(&key.as_str())) {
                    return Err(invalid(format!("Unknown rule binding '{key}'")));
                }
                if !vars.contains_key("command") {
                    return Err(invalid(format!("Rule '{head}' has no command")));
                }
                if vars.contains_key("rspfile") != vars.contains_key("rspfile_content") {
                    return Err(invalid(
                        "rspfile and rspfile_content must be specified together",
                    ));
                }
                let id = self.graph.rules.len();
                self.graph.rules.push(Rule {
                    name: head.into(),
                    vars,
                });
                self.scope_mut(scope)?.rules.insert(head.into(), id);
            }
            "pool" => {
                check_name(head)?;
                if self.graph.pool_ids.contains_key(head) {
                    return Err(invalid(format!("Duplicate pool '{head}'")));
                }
                let depth = vars
                    .get("depth")
                    .filter(|_| vars.len() == 1)
                    .ok_or_else(|| invalid("Expected a pool depth binding"))?
                    .in_file(&self.graph, scope)?
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| invalid("Invalid pool depth"))?;
                self.graph
                    .pool_ids
                    .insert(head.into(), self.graph.pools.len());
                self.graph.pools.push(Pool {
                    name: head.into(),
                    depth,
                });
            }
            _ => self.build(scope, head, vars)?,
        }
        Ok(())
    }

    fn build(
        &mut self,
        scope: usize,
        head: &str,
        vars: BTreeMap<String, EvalString>,
    ) -> Result<(), NinjaError> {
        let mut words = lexer::words(head)?.into_iter();
        let mut edge = Edge {
            scope,
            ..Edge::default()
        };
        for (key, value) in vars {
            let value = value.in_file(&self.graph, scope)?;
            self.graph.account_bytes(value.len())?;
            edge.vars.insert(key, value);
        }
        let mut implicit = false;
        for word in words.by_ref() {
            match word {
                Word::Colon => break,
                Word::Pipe if !implicit => implicit = true,
                Word::Text(raw) => {
                    let path = EvalString::parse(raw)?.in_edge(&self.graph, &edge)?;
                    let node = self.graph.intern(&path)?;
                    if implicit {
                        edge.implicit_out.push(node);
                    } else {
                        edge.explicit_out.push(node);
                    }
                }
                _ => return Err(invalid("Invalid build output list")),
            }
        }
        if edge.outputs().next().is_none() {
            return Err(invalid("Build statement has no outputs"));
        }
        let Some(Word::Text(rule)) = words.next() else {
            return Err(invalid("Expected a build rule after ':'"));
        };
        if rule != "phony" {
            edge.rule = Some(
                self.graph
                    .rule_id(scope, rule)
                    .ok_or_else(|| invalid(format!("Unknown rule '{rule}'")))?,
            );
        }
        let mut group = 0;
        for word in words {
            match word {
                Word::Pipe if group < 1 => group = 1,
                Word::OrderOnly if group < 2 => group = 2,
                Word::Validation if group < 3 => group = 3,
                Word::Text(raw) => {
                    let path = EvalString::parse(raw)?.in_edge(&self.graph, &edge)?;
                    let node = self.graph.intern(&path)?;
                    match group {
                        0 => edge.explicit_in.push(node),
                        1 => edge.implicit_in.push(node),
                        2 => edge.order_only.push(node),
                        _ => edge.validations.push(node),
                    }
                }
                _ => return Err(invalid("Invalid build input list")),
            }
        }
        let pool = self.graph.binding(&edge, "pool", false)?;
        if !pool.is_empty() {
            edge.pool = Some(
                *self
                    .graph
                    .pool_ids
                    .get(&pool)
                    .ok_or_else(|| invalid(format!("Unknown pool '{pool}'")))?,
            );
        }
        self.graph.add_edge(edge)
    }
}

fn check_name(name: &str) -> Result<(), NinjaError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| lexer::name_byte(byte) || byte == b'.')
    {
        return Err(invalid(format!("Invalid name '{name}'")));
    }
    Ok(())
}

pub(crate) fn check_version(value: &str) -> Result<(), NinjaError> {
    let version = |text: &str| {
        let mut parts = text.trim().split('.');
        Some((
            parts.next()?.parse::<u32>().ok()?,
            parts.next().unwrap_or("0").parse::<u32>().ok()?,
            parts.next().unwrap_or("0").parse::<u32>().ok()?,
        ))
    };
    let required =
        version(value).ok_or_else(|| invalid(format!("Invalid Ninja version '{value}'")))?;
    if Some(required) > version(NINJA_COMPAT_VERSION) {
        return Err(invalid(format!(
            "Manifest requires Ninja {value}. Supported version is {NINJA_COMPAT_VERSION}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn reads_includes_and_child_scope() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.seed_file(Path::new("/b/build.ninja"), b"ninja_required_version = 1.12.1\ninclude include.ninja\nsubninja child.ninja\nbuild $name: phony child\ndefault $name\n")?;
        host.seed_file(Path::new("/b/include.ninja"), b"name = parent\n")?;
        host.seed_file(
            Path::new("/b/child.ninja"),
            b"name = child\nbuild $name: phony\n",
        )?;
        let graph = parse_manifest(Path::new("/b"), None, &host)?;
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(graph.default_targets().collect::<Vec<_>>(), ["parent"]);
        Ok(())
    }

    #[test]
    fn applies_edge_bindings_to_paths_and_evaluates_values_in_file_scope() -> Result<(), NinjaError>
    {
        let host = PureHost::new("/b".into(), "/wefti".into());
        host.seed_file(Path::new("/b/build.ninja"), b"name = file\nrule r\n  command = echo $in $out $flags\nbuild $name: r $name.c\n  name = edge\n  flags = $name\n")?;
        let graph = parse_manifest(Path::new("/b"), None, &host)?;
        assert_eq!(
            graph.binding(&graph.edges[0], "command", true)?,
            "echo edge.c edge file"
        );
        Ok(())
    }

    #[test]
    fn rejects_malformed_manifests() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        for raw in [
            "include build.ninja\n",
            "build a: phony\nbuild a: phony\n",
            "  pool = console\n",
            "ninja_required_version = 1.14\n",
            "x = $!\n",
            "build a: phony |@ v || o\n",
            "x = ${}\n",
            "x = $\n",
        ] {
            host.seed_file(Path::new("/b/build.ninja"), raw.as_bytes())?;
            assert!(
                parse_manifest(Path::new("/b"), None, &host).is_err(),
                "{raw}"
            );
        }
        Ok(())
    }

    #[test]
    fn bounds_include_depth() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        for index in 0..70 {
            host.seed_file(
                Path::new(&format!("/b/{index}.ninja")),
                format!("include {}.ninja\n", index + 1).as_bytes(),
            )?;
        }
        assert!(parse_manifest(Path::new("/b"), Some(Path::new("0.ninja")), &host).is_err());
        Ok(())
    }
}
