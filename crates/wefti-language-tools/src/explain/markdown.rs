use core::fmt::Write;

use wefti_base::BString;

use super::{PackageExplainSummary, PackageOutcome, TargetExplainSummary};

const MAX_ITEMS: usize = 8;
const MAX_CHARS: usize = 240;

impl TargetExplainSummary<'_> {
    /// Render a short Markdown document for this target.
    #[must_use]
    pub fn render_markdown(&self) -> String {
        let mut output = format!("# Target {}\n\n", inline(self.target));
        if self.recorded == Some(false) {
            output.push_str("The configure receipt has no entry for this target.\n\n");
        }
        let configure = self.configure;
        field(&mut output, "Configure mode", &configure.mode);
        field(&mut output, "Generation decision", &configure.f0_decision);
        if let Some(generator) = &configure.generator {
            field(&mut output, "Generator", generator);
        }
        if let Some(changes) = &configure.listfile_changes {
            list(&mut output, "Changed listfiles", &changes.changed);
            list(&mut output, "Added listfiles", &changes.added);
            list(&mut output, "Removed listfiles", &changes.removed);
        }
        output
    }
}

impl PackageExplainSummary {
    /// Render a short Markdown document for this package lookup.
    #[must_use]
    pub fn render_markdown(&self) -> String {
        let mut output = format!("# Package {}\n\n", inline(&self.name));
        let outcome = match self.outcome {
            PackageOutcome::Found => "Found",
            PackageOutcome::NotFound => "Not found",
            PackageOutcome::Disabled => "Disabled",
            PackageOutcome::Error => "Error",
        };
        let _ = writeln!(output, "- Result: {outcome}");
        if let Some(version) = &self.version {
            field(&mut output, "Version", version);
        }
        if let Some(file) = &self.selected_file {
            field(&mut output, "Selected file", file);
        }
        list(&mut output, "Search paths", &self.search_paths);
        if self.candidates_omitted > 0 {
            let _ = writeln!(
                output,
                "\nThe trace omitted {} candidate records.",
                self.candidates_omitted
            );
        }
        output
    }
}

fn field(output: &mut String, label: &str, value: &[u8]) {
    let _ = writeln!(output, "- {label}: {}", inline(value));
}

fn list(output: &mut String, title: &str, entries: &[BString]) {
    if entries.is_empty() {
        return;
    }
    let _ = writeln!(output, "\n## {title}\n");
    for entry in entries.iter().take(MAX_ITEMS) {
        let _ = writeln!(output, "- {}", inline(entry));
    }
    if entries.len() > MAX_ITEMS {
        let _ = writeln!(output, "\n{} more entries.", entries.len() - MAX_ITEMS);
    }
}

fn inline(bytes: &[u8]) -> String {
    // Escape Markdown and HTML syntax. Keep all user text on one physical line.
    let input = String::from_utf8_lossy(bytes.get(..MAX_CHARS * 4).unwrap_or(bytes));
    let mut result = String::new();
    for (index, ch) in input.chars().enumerate() {
        if index == MAX_CHARS {
            result.push('…');
            break;
        }
        if ch.is_control() {
            result.push(' ');
        } else {
            if ch.is_ascii_punctuation() {
                result.push('\\');
            }
            result.push(ch);
        }
    }
    result
}
