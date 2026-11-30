//! Find references to user symbols and rename them across workspace files.
//!
//! The search reads listfile syntax, so it works with and without an evaluated
//! snapshot. It supports three kinds of symbols:
//! - targets and aliases (exact byte match),
//! - functions and macros (ASCII case-insensitive match),
//! - normal, cache, and option variables (exact byte match).
//!
//! A variable that a function, macro, or block declares (a parameter, or a
//! `set()` without `PARENT_SCOPE` or `CACHE`) is local to that scope. A rename
//! of a local variable changes only that scope.

use std::{collections::BTreeSet, ops::Range};

use rcmake_syntax::{ArgKind, CommandInvocation};

use crate::{
    analysis::Document,
    catalog::Topic,
    expression::{self, Kind as ExpressionKind},
    features::{command_name, payload},
    roles::{Arguments, Role, Variable},
};

/// Maximum number of locations that one request returns.
pub(crate) const MAX_LOCATIONS: usize = 4096;
/// Maximum number of symbol occurrences scanned in one document.
const MAX_OCCURRENCES: usize = 200_000;
/// Longest symbol name, in bytes.
const MAX_NAME_BYTES: usize = 1024;

/// Kind of a renameable symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SymbolKind {
    Target,
    Callable,
    Variable,
}

/// One document that a search reads.
pub(crate) struct Input<'a> {
    /// Client URI of the document.
    pub(crate) uri: String,
    /// Parsed document.
    pub(crate) doc: &'a Document,
    /// Version of an open document. `None` for a file read from disk.
    pub(crate) version: Option<i64>,
}

#[derive(Clone, Debug)]
struct Found {
    kind: SymbolKind,
    name: String,
    span: Range<usize>,
    declaration: bool,
    /// Enclosing function, macro, and block commands, outermost first.
    scopes: Vec<usize>,
    /// The write goes to the parent scope or to the cache.
    escapes: bool,
    /// The declaration creates an `IMPORTED` target.
    imported: bool,
}

/// Symbol occurrences in one document.
struct Scan {
    found: Vec<Found>,
    /// Pairs of a scope start and a variable name declared in that scope.
    local: BTreeSet<(usize, String)>,
}

impl Scan {
    fn new(doc: &Document) -> Self {
        let mut scan = Self {
            found: Vec::new(),
            local: BTreeSet::new(),
        };
        // Each open block, and whether it pushed a variable scope.
        let mut blocks: Vec<(&[u8], bool)> = Vec::new();
        let mut scopes: Vec<usize> = Vec::new();
        for command in doc.commands.iter() {
            if scan.found.len() >= MAX_OCCURRENCES {
                break;
            }
            let lower = command.lower.as_slice();
            if let Ok(name) = std::str::from_utf8(&command.name) {
                scan.push(
                    SymbolKind::Callable,
                    name,
                    command_name(command),
                    false,
                    &scopes,
                );
            }
            scan.arguments(doc, command, &scopes);
            if matches!(
                lower,
                b"function" | b"macro" | b"block" | b"if" | b"foreach" | b"while"
            ) {
                let scoped = match lower {
                    b"function" | b"macro" => true,
                    b"block" => block_scopes_variables(command),
                    _ => false,
                };
                blocks.push((lower, scoped));
                if scoped {
                    scopes.push(command.span.start);
                    if lower != b"block" {
                        scan.parameters(doc, command, &scopes);
                    }
                }
            } else if let Some(opening) = lower.strip_prefix(b"end")
                && blocks.last().is_some_and(|(open, _)| *open == opening)
                && blocks.pop().is_some_and(|(_, scoped)| scoped)
            {
                scopes.pop();
            }
        }
        scan
    }

    fn push(
        &mut self,
        kind: SymbolKind,
        name: &str,
        span: Range<usize>,
        declaration: bool,
        scopes: &[usize],
    ) -> Option<&mut Found> {
        if !simple_name(kind, name) || self.found.len() >= MAX_OCCURRENCES {
            return None;
        }
        self.found.push(Found {
            kind,
            name: name.to_owned(),
            span,
            declaration,
            scopes: scopes.to_vec(),
            escapes: false,
            imported: false,
        });
        self.found.last_mut()
    }

    fn parameters(&mut self, doc: &Document, command: &CommandInvocation, scopes: &[usize]) {
        let Some(scope) = scopes.last().copied() else {
            return;
        };
        for arg in command.args.iter().skip(1) {
            if arg.kind == ArgKind::Bracket {
                continue;
            }
            let Some(span) = payload(doc, arg) else {
                continue;
            };
            let Some(name) = doc.text.get(span.clone()) else {
                continue;
            };
            if self
                .push(SymbolKind::Variable, name, span, true, scopes)
                .is_some()
            {
                self.local.insert((scope, name.to_owned()));
            }
        }
    }

    fn arguments(&mut self, doc: &Document, command: &CommandInvocation, scopes: &[usize]) {
        let lower = command.lower.as_slice();
        let arguments = Arguments::new(command);
        let has = |word: &[u8]| command.args.iter().any(|arg| arg.text.as_slice() == word);
        let imported = matches!(lower, b"add_library" | b"add_executable") && has(b"IMPORTED");
        let condition = matches!(lower, b"if" | b"elseif" | b"while");
        let lists = (lower == b"foreach")
            .then(|| foreach_lists(command))
            .flatten();
        for (index, arg) in command.args.iter().enumerate() {
            if arg.kind == ArgKind::Bracket {
                continue;
            }
            let Some(span) = payload(doc, arg) else {
                continue;
            };
            let Some(raw) = doc.text.get(span.clone()) else {
                continue;
            };
            for expr in expression::expressions(raw) {
                let kind = match expr.kind {
                    ExpressionKind::Reference(Variable::Normal | Variable::Cache) => {
                        SymbolKind::Variable
                    }
                    ExpressionKind::Target => SymbolKind::Target,
                    _ => continue,
                };
                if let Some(name) = raw.get(expr.name.clone()) {
                    let name_span = span.start + expr.name.start..span.start + expr.name.end;
                    self.push(kind, name, name_span, false, scopes);
                }
            }
            if lower == b"function" || lower == b"macro" {
                if index == 0 {
                    self.push(SymbolKind::Callable, raw, span, true, scopes);
                }
                continue;
            }
            if arguments.keyword(index, arg).is_some() {
                continue;
            }
            match arguments.role(index) {
                Role::Target | Role::TargetDeclaration if expression::target_name(raw) => {
                    let declaration = arguments.role(index) == Role::TargetDeclaration;
                    if let Some(found) =
                        self.push(SymbolKind::Target, raw, span, declaration, scopes)
                    {
                        found.imported = declaration && imported;
                    }
                }
                Role::Variable(namespace @ (Variable::Normal | Variable::Cache)) => {
                    let (name, skip) = raw
                        .strip_prefix("CACHE{")
                        .and_then(|name| name.strip_suffix('}'))
                        .map_or((raw, 0), |name| (name, "CACHE{".len()));
                    let name_span = span.start + skip..span.start + skip + name.len();
                    let declaration = matches!(lower, b"set" | b"option");
                    let escapes = namespace == Variable::Cache || has(b"PARENT_SCOPE");
                    let local = declaration && !escapes && lower == b"set";
                    if let Some(found) =
                        self.push(SymbolKind::Variable, name, name_span, declaration, scopes)
                    {
                        found.escapes = escapes;
                    }
                    if local
                        && let Some(scope) = local_scope(doc, scopes)
                        && simple_name(SymbolKind::Variable, name)
                    {
                        self.local.insert((scope, name.to_owned()));
                    }
                }
                _ => {
                    let operand = condition.then(|| literal_operand(command, index)).flatten();
                    if operand == Some(Operand::Command) {
                        self.push(SymbolKind::Callable, raw, span, false, scopes);
                        continue;
                    }
                    let variable = (condition
                        && operand.is_none()
                        && arg.kind == ArgKind::Unquoted
                        && !is_keyword(raw)
                        && !raw
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || byte == b'.'))
                        || (lower == b"list" && index == 1)
                        || (lower == b"foreach" && index == 0)
                        || lists.as_ref().is_some_and(|lists| lists.contains(&index));
                    if variable {
                        self.push(SymbolKind::Variable, raw, span, false, scopes);
                    }
                }
            }
        }
    }

    /// Get the scope that binds a variable occurrence, or `None` for a global binding.
    fn binding(&self, found: &Found) -> Option<usize> {
        if found.kind != SymbolKind::Variable || found.escapes {
            return None;
        }
        found
            .scopes
            .iter()
            .rev()
            .copied()
            .find(|scope| self.local.contains(&(*scope, found.name.clone())))
    }
}

/// Return whether a `block()` command creates a variable scope.
///
/// A block without `SCOPE_FOR` creates both a variable and a policy scope.
/// With `SCOPE_FOR`, it creates a variable scope only if `VARIABLES` follows.
fn block_scopes_variables(command: &CommandInvocation) -> bool {
    let Some(start) = command
        .args
        .iter()
        .position(|arg| arg.kind == ArgKind::Unquoted && arg.text.as_slice() == b"SCOPE_FOR")
    else {
        return true;
    };
    command
        .args
        .iter()
        .skip(start + 1)
        .take_while(|arg| arg.text.as_slice() != b"PROPAGATE")
        .any(|arg| arg.text.as_slice() == b"VARIABLES")
}

/// Get the argument indexes of the list variables after `foreach(... IN LISTS`.
///
/// The list names end at `ITEMS`, because the arguments after `ITEMS` are values.
fn foreach_lists(command: &CommandInvocation) -> Option<Range<usize>> {
    let start = command
        .args
        .iter()
        .position(|arg| arg.text.as_slice() == b"LISTS")?
        + 1;
    let end = command
        .args
        .iter()
        .skip(start)
        .position(|arg| arg.text.as_slice() == b"ITEMS")
        .map_or(command.args.len(), |items| start + items);
    Some(start..end)
}

/// Kind of a condition operand that `if()` does not read as a variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand {
    /// The operand of `COMMAND`: the name of a command, function, or macro.
    Command,
    /// The operand of `TEST`, `POLICY`, or a file test such as `EXISTS`.
    Literal,
}

/// Unary condition operators whose operand `if()` uses as it is written.
const LITERAL_UNARY: &[&[u8]] = &[
    b"TEST",
    b"POLICY",
    b"EXISTS",
    b"IS_READABLE",
    b"IS_WRITABLE",
    b"IS_EXECUTABLE",
    b"IS_DIRECTORY",
    b"IS_SYMLINK",
    b"IS_ABSOLUTE",
];

/// Get the kind of the condition argument at `index` if `if()` does not
/// read it as a variable.
fn literal_operand(command: &CommandInvocation, index: usize) -> Option<Operand> {
    let unquoted = |at: usize, words: &[&[u8]]| {
        command.args.get(at).is_some_and(|arg| {
            arg.kind == ArgKind::Unquoted && words.contains(&arg.text.as_slice())
        })
    };
    let previous = index.checked_sub(1)?;
    if unquoted(previous, &[b"COMMAND"]) {
        return Some(Operand::Command);
    }
    (unquoted(previous, LITERAL_UNARY)
        || unquoted(previous, &[b"IS_NEWER_THAN"])
        || unquoted(index + 1, &[b"IS_NEWER_THAN"]))
    .then_some(Operand::Literal)
}

/// Return whether `name` is a valid new target name.
///
/// Each `:` must be part of a `::` separator between two non-empty parts.
/// A plain target can get a `::` name only if its old name has one, because
/// CMake allows `::` only in `ALIAS` and `IMPORTED` target names.
fn valid_target_name(name: &str, old: &str) -> bool {
    simple_name(SymbolKind::Target, name)
        && expression::target_name(name)
        && name
            .split("::")
            .all(|part| !part.is_empty() && !part.contains(':'))
        && (!name.contains(':') || old.contains("::"))
}

/// Get the innermost function or block scope. A macro body writes to its caller's scope.
fn local_scope(doc: &Document, scopes: &[usize]) -> Option<usize> {
    scopes.iter().rev().copied().find(|start| {
        let start = *start;
        doc.commands
            .iter()
            .find(|command| command.span.start == start)
            .is_some_and(|command| command.lower.as_slice() != b"macro")
    })
}

fn simple_name(kind: SymbolKind, name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return false;
    }
    match kind {
        SymbolKind::Callable => {
            name.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && !name.as_bytes().first().is_some_and(u8::is_ascii_digit)
        }
        SymbolKind::Target => name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-:".contains(&byte)),
        SymbolKind::Variable => name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-/".contains(&byte)),
    }
}

const KEYWORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "COMMAND",
    "POLICY",
    "TARGET",
    "TEST",
    "DEFINED",
    "EXISTS",
    "IS_READABLE",
    "IS_WRITABLE",
    "IS_EXECUTABLE",
    "IS_DIRECTORY",
    "IS_SYMLINK",
    "IS_ABSOLUTE",
    "IS_NEWER_THAN",
    "MATCHES",
    "LESS",
    "GREATER",
    "EQUAL",
    "LESS_EQUAL",
    "GREATER_EQUAL",
    "STRLESS",
    "STRGREATER",
    "STREQUAL",
    "STRLESS_EQUAL",
    "STRGREATER_EQUAL",
    "VERSION_LESS",
    "VERSION_GREATER",
    "VERSION_EQUAL",
    "VERSION_LESS_EQUAL",
    "VERSION_GREATER_EQUAL",
    "PATH_EQUAL",
    "IN_LIST",
    "ON",
    "OFF",
    "YES",
    "NO",
    "TRUE",
    "FALSE",
    "Y",
    "N",
    "IGNORE",
    "NOTFOUND",
    "CACHE",
    "ENV",
    "PARENT_SCOPE",
];

fn is_keyword(name: &str) -> bool {
    KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(name))
}

fn reserved_variable(name: &str) -> bool {
    ["CMAKE_", "PROJECT_", "CTEST_", "CPACK_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || Topic::Variable.lookup(name).is_some()
}

fn same_name(kind: SymbolKind, left: &str, right: &str) -> bool {
    if kind == SymbolKind::Callable {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// A symbol selected at the cursor.
struct Symbol {
    kind: SymbolKind,
    name: String,
    span: Range<usize>,
    /// The file index and scope start of a local variable.
    local: Option<(usize, usize)>,
}

/// References to one symbol across a set of documents.
pub(crate) struct Search<'a> {
    files: &'a [Input<'a>],
    scans: Vec<Scan>,
    symbol: Symbol,
}

/// A reason why the server cannot rename a symbol.
pub(crate) type RenameError = &'static str;

/// Byte spans to replace, grouped by file index.
pub(crate) type FileEdits = Vec<(usize, Vec<Range<usize>>)>;

impl<'a> Search<'a> {
    /// Select the symbol at `offset` in `files[current]`.
    pub(crate) fn at(files: &'a [Input<'a>], current: usize, offset: usize) -> Option<Self> {
        let scans: Vec<Scan> = files.iter().map(|input| Scan::new(input.doc)).collect();
        let scan = scans.get(current)?;
        let found = scan
            .found
            .iter()
            .filter(|found| found.span.start <= offset && offset <= found.span.end)
            .min_by_key(|found| found.span.len())?;
        let local = scan.binding(found).map(|scope| (current, scope));
        let symbol = Symbol {
            kind: found.kind,
            name: found.name.clone(),
            span: found.span.clone(),
            local,
        };
        Some(Self {
            files,
            scans,
            symbol,
        })
    }

    /// Get the byte span of the symbol name at the cursor.
    pub(crate) fn span(&self) -> Range<usize> {
        self.symbol.span.clone()
    }

    fn matches(&self) -> impl Iterator<Item = (usize, &Found)> + '_ {
        let symbol = &self.symbol;
        self.scans.iter().enumerate().flat_map(move |(file, scan)| {
            scan.found
                .iter()
                .filter(move |found| {
                    found.kind == symbol.kind
                        && same_name(symbol.kind, &found.name, &symbol.name)
                        && match symbol.local {
                            Some((owner, scope)) => {
                                owner == file && scan.binding(found) == Some(scope)
                            }
                            None => scan.binding(found).is_none(),
                        }
                })
                .map(move |found| (file, found))
        })
    }

    /// Get each reference as a file index and a byte span, capped at [MAX_LOCATIONS].
    pub(crate) fn references(&self, include_declaration: bool) -> Vec<(usize, Range<usize>)> {
        self.matches()
            .filter(|(_, found)| include_declaration || !found.declaration)
            .map(|(file, found)| (file, found.span.clone()))
            .take(MAX_LOCATIONS)
            .collect()
    }

    /// Check that the symbol is a user symbol that the server can rename.
    pub(crate) fn check_renameable(&self) -> Result<(), RenameError> {
        let symbol = &self.symbol;
        let mut declarations = self.matches().filter(|(_, found)| found.declaration);
        match symbol.kind {
            SymbolKind::Callable => {
                if Topic::Command
                    .lookup(&symbol.name.to_ascii_lowercase())
                    .is_some()
                {
                    return Err("Cannot rename a built-in command.");
                }
            }
            SymbolKind::Variable => {
                if reserved_variable(&symbol.name) {
                    return Err("Cannot rename a CMake variable.");
                }
            }
            SymbolKind::Target => {
                if self
                    .matches()
                    .any(|(_, found)| found.declaration && found.imported)
                {
                    return Err("Cannot rename an IMPORTED target.");
                }
            }
        }
        if declarations.next().is_none() {
            return Err("The workspace does not declare this symbol.");
        }
        Ok(())
    }

    /// Check a new name and get the edits for each file.
    pub(crate) fn rename(&self, new_name: &str) -> Result<FileEdits, RenameError> {
        self.check_renameable()?;
        let symbol = &self.symbol;
        let valid = match symbol.kind {
            SymbolKind::Target => valid_target_name(new_name, &symbol.name),
            kind => simple_name(kind, new_name),
        };
        if !valid {
            return Err("The new name is not a valid name for this symbol.");
        }
        if is_keyword(new_name) {
            return Err("The new name is a CMake keyword.");
        }
        match symbol.kind {
            SymbolKind::Callable
                if Topic::Command
                    .lookup(&new_name.to_ascii_lowercase())
                    .is_some() =>
            {
                return Err("The new name is a built-in command.");
            }
            SymbolKind::Variable if reserved_variable(new_name) => {
                return Err("The new name is a reserved CMake variable.");
            }
            _ => {}
        }
        if !same_name(symbol.kind, new_name, &symbol.name) && self.collides(new_name) {
            return Err("Another symbol already uses the new name.");
        }
        let mut edits: Vec<(usize, Vec<Range<usize>>)> = Vec::new();
        for (file, found) in self.matches() {
            match edits.last_mut() {
                Some((last, spans)) if *last == file => spans.push(found.span.clone()),
                _ => edits.push((file, vec![found.span.clone()])),
            }
        }
        Ok(edits)
    }

    /// Return whether the new name is already in use where the rename applies.
    ///
    /// For a local variable, any occurrence of the new name in the scope
    /// collides, also a read of an outer variable. The rename would bind that
    /// read to the renamed local variable. For other symbols, a declaration
    /// of the new name collides.
    fn collides(&self, new_name: &str) -> bool {
        let symbol = &self.symbol;
        self.scans.iter().enumerate().any(|(file, scan)| {
            scan.found.iter().any(|found| {
                found.kind == symbol.kind
                    && same_name(symbol.kind, &found.name, new_name)
                    && match symbol.local {
                        Some((owner, scope)) => owner == file && found.scopes.contains(&scope),
                        None => found.declaration,
                    }
            })
        })
    }

    /// Get the document inputs of this search.
    pub(crate) fn files(&self) -> &'a [Input<'a>] {
        self.files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>(docs: &'a [(&'a str, Document)]) -> Vec<Input<'a>> {
        docs.iter()
            .map(|(uri, doc)| Input {
                uri: (*uri).to_owned(),
                doc,
                version: Some(1),
            })
            .collect()
    }

    fn texts(files: &[Input<'_>], refs: &[(usize, Range<usize>)]) -> Vec<(usize, String)> {
        refs.iter()
            .filter_map(|(file, span)| {
                Some((
                    *file,
                    files.get(*file)?.doc.text.get(span.clone())?.to_owned(),
                ))
            })
            .collect()
    }

    #[test]
    fn finds_targets_and_functions_across_files() {
        let root = "add_library(core STATIC a.c)\nfunction(Helper x)\n  message(${x})\nendfunction()\nadd_subdirectory(app)\n";
        let app =
            "add_executable(app main.c)\ntarget_link_libraries(app PRIVATE core)\nhelper(1)\n";
        let docs = [
            ("file:///w/CMakeLists.txt", Document::new(root.into(), 1)),
            ("file:///w/app/CMakeLists.txt", Document::new(app.into(), 1)),
        ];
        let files = inputs(&docs);
        let offset = app.find("core").unwrap_or_default();
        let search = Search::at(&files, 1, offset);
        let refs = search
            .map(|search| search.references(true))
            .unwrap_or_default();
        assert_eq!(
            texts(&files, &refs),
            [(0, "core".into()), (1, "core".into())]
        );
        let search = Search::at(&files, 1, offset);
        let refs = search
            .map(|search| search.references(false))
            .unwrap_or_default();
        assert_eq!(texts(&files, &refs), [(1, "core".into())]);

        let offset = app.find("helper").unwrap_or_default();
        let search = Search::at(&files, 1, offset);
        let refs = search
            .map(|search| search.references(true))
            .unwrap_or_default();
        assert_eq!(
            texts(&files, &refs),
            [(0, "Helper".into()), (1, "helper".into())]
        );
    }

    #[test]
    fn isolates_local_variables_by_scope() {
        let text = "set(x 1)\nmessage(${x})\nfunction(f)\n  set(x 2)\n  message(${x})\nendfunction()\nif(x)\nendif()\n";
        let docs = [("file:///w/CMakeLists.txt", Document::new(text.into(), 1))];
        let files = inputs(&docs);
        let local = text.find("${x})\nendfunction").unwrap_or_default() + 2;
        let search = Search::at(&files, 0, local);
        let edits = search.map(|search| search.rename("z")).and_then(Result::ok);
        let spans = edits
            .and_then(|edits| edits.into_iter().next())
            .map(|(_, spans)| spans)
            .unwrap_or_default();
        let starts: Vec<_> = spans.iter().map(|span| span.start).collect();
        assert_eq!(
            starts,
            [text.find("set(x 2)").unwrap_or_default() + 4, local]
        );

        let global = text.find("${x}").unwrap_or_default() + 2;
        let search = Search::at(&files, 0, global);
        let refs = search
            .map(|search| search.references(true))
            .unwrap_or_default();
        assert_eq!(
            refs.len(),
            3,
            "set, message, and if() refer to the global x"
        );
    }

    #[test]
    fn rejects_builtins_imported_targets_and_external_symbols() {
        let text = "add_library(ext::lib IMPORTED UNKNOWN)\nadd_library(mine STATIC a.c)\nset(CMAKE_CXX_STANDARD 20)\nmessage(${UNDECLARED})\ntarget_link_libraries(mine PRIVATE Other::Thing)\n";
        let docs = [("file:///w/CMakeLists.txt", Document::new(text.into(), 1))];
        let files = inputs(&docs);
        let check = |word: &str, skip: usize| {
            let offset = text.find(word).unwrap_or_default() + skip;
            Search::at(&files, 0, offset).map(|search| search.check_renameable())
        };
        assert_eq!(
            check("add_library", 0),
            Some(Err("Cannot rename a built-in command."))
        );
        assert_eq!(
            check("ext::lib", 0),
            Some(Err("Cannot rename an IMPORTED target."))
        );
        assert_eq!(
            check("CMAKE_CXX_STANDARD", 0),
            Some(Err("Cannot rename a CMake variable."))
        );
        assert_eq!(
            check("UNDECLARED", 0),
            Some(Err("The workspace does not declare this symbol."))
        );
        assert_eq!(
            check("Other::Thing", 0),
            Some(Err("The workspace does not declare this symbol."))
        );
        assert_eq!(check("mine", 0), Some(Ok(())));
        let offset = text.find("mine").unwrap_or_default();
        let search = Search::at(&files, 0, offset);
        assert!(
            search
                .as_ref()
                .is_some_and(|search| search.rename("NOT").is_err())
        );
        assert!(
            search
                .as_ref()
                .is_some_and(|search| search.rename("bad name").is_err())
        );
        assert!(
            search
                .as_ref()
                .is_some_and(|search| search.rename("ext::lib").is_err())
        );
        assert!(search.is_some_and(|search| search.rename("renamed").is_ok()));
    }

    fn single(text: &str) -> Vec<(&'static str, Document)> {
        vec![("file:///w/CMakeLists.txt", Document::new(text.into(), 1))]
    }

    fn reference_texts(text: &str, word: &str) -> Vec<String> {
        let docs = single(text);
        let files = inputs(&docs);
        let offset = text.find(word).unwrap_or_default();
        let refs = Search::at(&files, 0, offset)
            .map(|search| search.references(true))
            .unwrap_or_default();
        texts(&files, &refs)
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    #[test]
    fn a_local_rename_rejects_a_name_read_in_the_scope() {
        let text = "set(outer 1)\nfunction(f)\n  set(inner 2)\n  message(${inner} ${outer})\nendfunction()\n";
        let docs = single(text);
        let files = inputs(&docs);
        let offset = text.find("inner 2").unwrap_or_default();
        let search = Search::at(&files, 0, offset);
        assert_eq!(
            search.as_ref().map(|search| search.rename("outer")),
            Some(Err("Another symbol already uses the new name."))
        );
        assert!(search.is_some_and(|search| search.rename("fresh").is_ok()));
    }

    #[test]
    fn a_target_rename_rejects_bad_colons_and_a_leading_dash() {
        let text = "add_library(core STATIC a.c)\nadd_library(ns::core ALIAS core)\n";
        let docs = single(text);
        let files = inputs(&docs);
        let plain = Search::at(&files, 0, text.find("core").unwrap_or_default());
        for bad in ["A:B", "A:", "-foo", "ns::lib"] {
            assert!(
                plain
                    .as_ref()
                    .is_some_and(|search| search.rename(bad).is_err()),
                "{bad}"
            );
        }
        assert!(plain.is_some_and(|search| search.rename("base").is_ok()));
        let alias = Search::at(&files, 0, text.find("ns::core").unwrap_or_default());
        for bad in ["A:B", "A::", "::A", "A:::B", "A::::B"] {
            assert!(
                alias
                    .as_ref()
                    .is_some_and(|search| search.rename(bad).is_err()),
                "{bad}"
            );
        }
        assert!(alias.is_some_and(|search| search.rename("other::core").is_ok()));
    }

    #[test]
    fn foreach_items_are_values_not_variables() {
        let text = "set(l 1)\nset(a 2)\nforeach(v IN LISTS l ITEMS a)\nendforeach()\n";
        assert_eq!(reference_texts(text, "a 2"), ["a"]);
        assert_eq!(reference_texts(text, "l 1"), ["l", "l"]);
    }

    #[test]
    fn literal_condition_operands_are_not_variables() {
        let text = "function(helper)\nendfunction()\nset(path 1)\nif(COMMAND helper AND EXISTS path AND TEST path AND POLICY path)\nendif()\n";
        assert_eq!(reference_texts(text, "path 1"), ["path"]);
        assert_eq!(reference_texts(text, "helper"), ["helper", "helper"]);
    }

    #[test]
    fn a_policy_only_block_does_not_isolate_variables() {
        let text = "block(SCOPE_FOR POLICIES)\n  set(x 1)\nendblock()\nmessage(${x})\n";
        assert_eq!(reference_texts(text, "x 1"), ["x", "x"]);
        let text = "block(SCOPE_FOR POLICIES VARIABLES)\n  set(x 1)\nendblock()\nmessage(${x})\n";
        assert_eq!(reference_texts(text, "x 1"), ["x"]);
        let text = "block()\n  set(x 1)\nendblock()\nmessage(${x})\n";
        assert_eq!(reference_texts(text, "x 1"), ["x"]);
    }
}
