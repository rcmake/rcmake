use std::collections::{BTreeMap, BTreeSet};

use wefti_syntax::Argument;
use wefti_syntax::concrete::ConcreteListFile;

use crate::fmt::TextEdit;
use crate::lint::LintLimits;
use crate::lint::edits::{CommandView, previous_close_token, remove_command_line};

use super::view::{View, edit};
use super::{INCLUDE_DIRECTORIES, LINK_LIBRARIES, ModernizeError, ModernizeOptions, TLL, rules};

struct Target<'a> {
    name: &'a [u8],
    declaration: View<'a>,
}

pub(super) struct Directory<'a> {
    targets: Vec<Target<'a>>,
    top_level: BTreeSet<usize>,
    link_conflict: bool,
    remaining_bytes: usize,
}

impl<'a> Directory<'a> {
    pub(super) fn new(
        source: &'a [u8],
        file: &'a ConcreteListFile,
        opts: &ModernizeOptions,
    ) -> Self {
        let mut directory = Self {
            targets: Vec::new(),
            top_level: BTreeSet::new(),
            link_conflict: false,
            remaining_bytes: LintLimits::default().max_input_bytes,
        };
        if !opts.selects(INCLUDE_DIRECTORIES) && !opts.selects(LINK_LIBRARIES) {
            return directory;
        }
        let converts_plain_link = opts.selects(TLL);
        let mut depth = 0usize;
        let mut names = BTreeSet::new();
        let mut blocked_links = BTreeSet::new();
        for (index, command) in file.list_file.commands.iter().enumerate() {
            match command.lower.as_slice() {
                b"if" | b"while" | b"foreach" | b"block" | b"macro" | b"function" => depth += 1,
                b"endif" | b"endwhile" | b"endforeach" | b"endblock" | b"endmacro"
                | b"endfunction" => {
                    depth = depth.saturating_sub(1);
                }
                b"include_directories" | b"link_libraries" if depth == 0 => {
                    directory.top_level.insert(index);
                }
                b"add_library" | b"add_executable" if depth == 0 => {
                    if let Some(declaration) = View::new(source, file, index)
                        && let Some(name) = build_target(declaration)
                        && names.insert(name)
                    {
                        directory.targets.push(Target { name, declaration });
                    }
                }
                b"target_link_libraries" => {
                    let Some((target, libraries)) = command.args.split_first() else {
                        continue;
                    };
                    if libraries.is_empty()
                        || libraries.iter().any(|arg| rules::link_keyword(&arg.text))
                    {
                        continue;
                    }
                    // A target must use one link signature in all its calls.
                    if !converts_plain_link
                        || !rules::link_items(libraries)
                        || View::new(source, file, index).is_none()
                    {
                        if let Some(name) = literal_target(target) {
                            blocked_links.insert(name);
                        } else {
                            directory.link_conflict = true;
                        }
                    }
                }
                _ => {}
            }
        }
        directory.link_conflict |= !names.is_disjoint(&blocked_links);
        directory
    }

    pub(super) fn rewrite(
        &mut self,
        view: View<'a>,
        include: bool,
        enabled: bool,
        insertions: &mut BTreeMap<usize, Vec<u8>>,
    ) -> Result<Option<Vec<TextEdit>>, ModernizeError> {
        let index = view.concrete.command_index;
        if self.targets.is_empty() || !self.top_level.contains(&index) {
            return Ok(None);
        }
        let Some(rewrite) = Rewrite::new(view, include) else {
            return Ok(None);
        };
        if !include && self.link_conflict {
            return Ok(None);
        }
        if !enabled {
            return Ok(Some(Vec::new()));
        }
        let raw_arguments = rewrite.raw_arguments(view);
        let bytes = raw_arguments
            .len()
            .saturating_add(rewrite.command.len() + 32);
        let mut edits = None;
        for target in &self.targets {
            let anchor = if target.declaration.concrete.command_index < index {
                view
            } else {
                target.declaration
            };
            let offset = anchor.after_line();
            let separator = anchor.line_separator(offset);
            let cost = bytes.saturating_add(target.name.len() + separator.len());
            self.remaining_bytes = self
                .remaining_bytes
                .checked_sub(cost)
                .ok_or(ModernizeError::Budget)?;
            if anchor.concrete.command_index == index && edits.is_none() {
                edits = rewrite.replace(view, target.name);
                continue;
            }
            let insertion = insertions.entry(offset).or_default();
            insertion.extend_from_slice(&separator);
            insertion.extend_from_slice(rewrite.command);
            insertion.push(b'(');
            insertion.extend(rewrite.prefix(target.name));
            insertion.push(b' ');
            insertion.extend_from_slice(&raw_arguments);
            insertion.push(b')');
        }
        Ok(edits.or_else(|| remove_directory_command(view)))
    }
}

fn literal_target(arg: &Argument) -> Option<&[u8]> {
    let name = arg.text.as_slice();
    (!name.is_empty()
        && name.iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+' | b':')
        }))
    .then_some(name)
}

fn build_target(view: View<'_>) -> Option<&[u8]> {
    let (target, args) = view.args().split_first()?;
    if args
        .iter()
        .any(|arg| matches!(arg.text.as_slice(), b"ALIAS" | b"IMPORTED" | b"INTERFACE"))
    {
        return None;
    }
    literal_target(target)
}

struct Rewrite<'a> {
    command: &'static [u8],
    modifiers: &'a [Argument],
    arguments: &'a [Argument],
    system: bool,
    before: bool,
}

impl<'a> Rewrite<'a> {
    fn new(view: View<'a>, include: bool) -> Option<Self> {
        let args = view.args();
        let mut system = false;
        let mut order = None;
        let mut modifiers = 0;
        if include {
            for arg in args {
                match arg.text.as_slice() {
                    b"SYSTEM" if !system => system = true,
                    b"BEFORE" if order.is_none() => order = Some(true),
                    b"AFTER" if order.is_none() => order = Some(false),
                    b"SYSTEM" | b"BEFORE" | b"AFTER" => return None,
                    _ => break,
                }
                modifiers += 1;
            }
        }
        let arguments = args.get(modifiers..)?;
        arguments.first()?;
        if !include && !rules::link_items(arguments) {
            return None;
        }
        Some(Self {
            command: if include {
                b"target_include_directories"
            } else {
                b"target_link_libraries"
            },
            modifiers: args.get(..modifiers)?,
            arguments,
            system,
            before: order == Some(true),
        })
    }

    fn prefix(&self, name: &[u8]) -> Vec<u8> {
        let mut prefix = name.to_vec();
        if self.system {
            prefix.extend_from_slice(b" SYSTEM");
        }
        if self.before {
            prefix.extend_from_slice(b" BEFORE");
        }
        prefix.extend_from_slice(b" PRIVATE");
        prefix
    }

    fn raw_arguments(&self, view: View<'_>) -> Vec<u8> {
        let mut result = Vec::new();
        for arg in self.arguments {
            if !result.is_empty() {
                result.push(b' ');
            }
            if let Some(raw) = view.raw(arg) {
                result.extend_from_slice(raw);
            }
        }
        result
    }

    fn replace(&self, view: View<'_>, name: &[u8]) -> Option<Vec<TextEdit>> {
        let open = view.open()?;
        let mut prefix = vec![b'('];
        prefix.extend(self.prefix(name));
        let preceding = self.modifiers.last().map_or(open.end, |arg| arg.span.end);
        if self.arguments.first()?.span.start == preceding {
            prefix.push(b' ');
        }
        let mut edits = vec![edit(view.name()?, self.command), edit(open, prefix)];
        edits.extend(self.modifiers.iter().map(|arg| view.remove_arg(arg)));
        Some(edits)
    }
}

fn remove_directory_command(view: View<'_>) -> Option<Vec<TextEdit>> {
    let index = view.concrete.command_index;
    if let Some(fix) = remove_command_line(
        CommandView::new(view.file, index)?,
        view.source,
        previous_close_token(view.file, index),
    ) {
        return Some(fix.edits);
    }
    let trivia = view.command_trivia()?;
    Some(vec![edit(view.command.span.clone(), trivia)])
}
