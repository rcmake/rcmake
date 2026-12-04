// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;

use crate::graph::{Edge, Manifest};
use crate::{NinjaError, invalid, lexer};

const MAX_EXPANSION: usize = 1024 * 1024;

#[derive(Debug)]
enum Part {
    Literal(String),
    Variable(String),
}

#[derive(Debug)]
pub(crate) struct EvalString(Vec<Part>);

impl EvalString {
    pub(crate) fn parse(raw: &str) -> Result<Self, NinjaError> {
        let mut parts = Vec::new();
        let mut rest = raw;
        while let Some((literal, escape)) = rest.split_once('$') {
            if !literal.is_empty() {
                parts.push(Part::Literal(literal.into()));
            }
            match escape.as_bytes().first() {
                Some(b'$' | b' ' | b':') => {
                    let (escaped, tail) = escape.split_at(1);
                    parts.push(Part::Literal(escaped.into()));
                    rest = tail;
                }
                Some(b'{') => {
                    let (name, tail) = escape
                        .strip_prefix('{')
                        .unwrap_or(escape)
                        .split_once('}')
                        .ok_or_else(|| invalid("Unclosed Ninja variable"))?;
                    if name.is_empty()
                        || !name
                            .bytes()
                            .all(|byte| lexer::name_byte(byte) || byte == b'.')
                    {
                        return Err(invalid("Invalid Ninja variable name"));
                    }
                    parts.push(Part::Variable(name.into()));
                    rest = tail;
                }
                _ => {
                    let len = escape
                        .bytes()
                        .take_while(|&byte| lexer::name_byte(byte))
                        .count();
                    if len == 0 {
                        return Err(invalid("Invalid dollar escape in Ninja file"));
                    }
                    let (name, tail) = escape.split_at(len);
                    parts.push(Part::Variable(name.into()));
                    rest = tail;
                }
            }
        }
        if !rest.is_empty() {
            parts.push(Part::Literal(rest.into()));
        }
        Ok(Self(parts))
    }

    fn append<'a>(
        &'a self,
        output: &mut String,
        variable: &mut impl FnMut(&'a str, &mut String) -> Result<(), NinjaError>,
    ) -> Result<(), NinjaError> {
        for part in &self.0 {
            match part {
                Part::Literal(value) => append(output, value)?,
                Part::Variable(name) => variable(name, output)?,
            }
        }
        Ok(())
    }

    pub(crate) fn in_file(&self, graph: &Manifest, scope: usize) -> Result<String, NinjaError> {
        self.in_scope(graph, scope, None)
    }

    pub(crate) fn in_edge(&self, graph: &Manifest, edge: &Edge) -> Result<String, NinjaError> {
        self.in_scope(graph, edge.scope, Some(&edge.vars))
    }

    fn in_scope(
        &self,
        graph: &Manifest,
        scope: usize,
        local: Option<&BTreeMap<String, String>>,
    ) -> Result<String, NinjaError> {
        let mut output = String::new();
        self.append(&mut output, &mut |key, output| {
            let value = local
                .and_then(|vars| vars.get(key))
                .map_or_else(|| graph.file_binding(scope, key), String::as_str);
            append(output, value)
        })?;
        Ok(output)
    }
}

fn append(output: &mut String, value: &str) -> Result<(), NinjaError> {
    if output.len().saturating_add(value.len()) > MAX_EXPANSION {
        return Err(invalid("Ninja variable expansion exceeds the size limit"));
    }
    output.push_str(value);
    Ok(())
}

impl Manifest {
    pub(crate) fn file_binding(&self, mut scope: usize, key: &str) -> &str {
        while let Some(current) = self.scopes.get(scope) {
            if let Some(value) = current.vars.get(key) {
                return value;
            }
            let Some(parent) = current.parent else { break };
            scope = parent;
        }
        ""
    }

    pub(crate) fn rule_id(&self, mut scope: usize, name: &str) -> Option<usize> {
        loop {
            let current = self.scopes.get(scope)?;
            if let Some(&id) = current.rules.get(name) {
                return Some(id);
            }
            scope = current.parent?;
        }
    }

    pub(crate) fn binding(
        &self,
        edge: &Edge,
        name: &str,
        escape: bool,
    ) -> Result<String, NinjaError> {
        let mut output = String::new();
        self.expand(edge, name, escape, &mut Vec::new(), &mut output)?;
        Ok(output)
    }

    fn expand<'a>(
        &'a self,
        edge: &Edge,
        name: &'a str,
        escape: bool,
        stack: &mut Vec<&'a str>,
        output: &mut String,
    ) -> Result<(), NinjaError> {
        if matches!(name, "in" | "out" | "in_newline") {
            let nodes = if name == "out" {
                &edge.explicit_out
            } else {
                &edge.explicit_in
            };
            let sep = if name == "in_newline" { "\n" } else { " " };
            for (index, &node) in nodes.iter().enumerate() {
                if index > 0 {
                    append(output, sep)?;
                }
                let path = self.command_path(node);
                if escape {
                    append(output, &shell_quote(path, self.windows))?;
                } else {
                    append(output, path)?;
                }
            }
            return Ok(());
        }
        if let Some(value) = edge.vars.get(name) {
            return append(output, value);
        }
        if let Some(value) = edge
            .rule
            .and_then(|id| self.rules.get(id))
            .and_then(|rule| rule.vars.get(name))
        {
            if stack.len() >= 64 || stack.contains(&name) {
                return Err(invalid(format!("Recursive Ninja rule binding '{name}'")));
            }
            stack.push(name);
            value.append(output, &mut |key, output| {
                self.expand(edge, key, escape, stack, output)
            })?;
            stack.pop();
            return Ok(());
        }
        append(output, self.file_binding(edge.scope, name))
    }
}

pub(crate) fn shell_quote(path: &str, windows: bool) -> String {
    if windows {
        let mut output = Vec::new();
        wefti_base::shell::windows_argument(path.as_bytes(), &mut output, false);
        String::from_utf8_lossy(&output).into_owned()
    } else if path
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_+-./".contains(&byte))
    {
        path.into()
    } else {
        let output = wefti_base::shell::quote_always(path.as_bytes());
        String::from_utf8_lossy(output.as_slice()).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_manifest;
    use std::path::Path;
    use wefti_host::PureHost;

    #[test]
    fn file_and_rule_scopes_and_quoting() -> Result<(), NinjaError> {
        let host = PureHost::new("/build".into(), "/wefti".into());
        host.seed_file(Path::new("/build/build.ninja"), b"a.b = early\nrule r\n  command = $arg $in $out $$ ${a.b}\nbuild out$ put | side: r a'b | hidden || order\n  arg = ${a.b}\na.b = late\n")?;
        let graph = parse_manifest(Path::new("/build"), None, &host)?;
        assert_eq!(
            graph.binding(&graph.edges[0], "command", true)?,
            "early 'a'\\''b' 'out put' $ late"
        );
        assert_eq!(shell_quote("a b\\", true), "\"a b\\\\\"");
        assert!(EvalString::parse("${{invalid}").is_err());
        Ok(())
    }
}
