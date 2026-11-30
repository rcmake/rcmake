//! Client settings for the language server.
//!
//! The editor extensions send one flat object, either in the `initialize`
//! request (`initializationOptions`) or in `workspace/didChangeConfiguration`
//! (`settings`):
//!
//! ```json
//! { "buildDirectory": "build", "configurePreset": "debug",
//!   "dimInactiveBranches": true, "syncCompileCommandsOnSave": true }
//! ```
//!
//! The server also accepts the same object under an `rcmake` key.

use rcmake_json::Value;

use crate::json::{get, string};

/// Longest accepted text setting, in bytes.
const MAX_SETTING_BYTES: usize = 4096;

/// Settings that the client supplies. A field is `None` when the client did not set it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LspSettings {
    /// Build directory, absolute or relative to the workspace root (`buildDirectory`).
    pub build_directory: Option<String>,
    /// Configure preset name (`configurePreset`).
    pub configure_preset: Option<String>,
    /// Dim `if()` branches that did not run (`dimInactiveBranches`).
    pub dim_inactive_branches: Option<bool>,
    /// Write `compile_commands.json` after a listfile save (`syncCompileCommandsOnSave`).
    pub sync_compile_commands_on_save: Option<bool>,
}

impl LspSettings {
    /// Read settings from a flat object or from an object with an `rcmake` member.
    ///
    /// Return `None` when the value is not an object. Ignore fields with the
    /// wrong type, empty text, or text longer than 4096 bytes.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        if !matches!(value, Value::Object(_)) {
            return None;
        }
        let table = get(value, "rcmake")
            .filter(|nested| matches!(nested, Value::Object(_)))
            .unwrap_or(value);
        let text = |key: &str| {
            get(table, key)
                .and_then(string)
                .filter(|text| !text.trim().is_empty() && text.len() <= MAX_SETTING_BYTES)
                .map(str::to_owned)
        };
        let flag = |key: &str| match get(table, key) {
            Some(Value::Bool(flag)) => Some(*flag),
            _ => None,
        };
        Some(Self {
            build_directory: text("buildDirectory"),
            configure_preset: text("configurePreset"),
            dim_inactive_branches: flag("dimInactiveBranches"),
            sync_compile_commands_on_save: flag("syncCompileCommandsOnSave"),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::json::object;

    use super::*;

    #[test]
    fn reads_flat_and_nested_settings() {
        let flat = object([
            ("buildDirectory", Value::string("out")),
            ("configurePreset", Value::string("dev")),
            ("dimInactiveBranches", Value::Bool(false)),
            ("syncCompileCommandsOnSave", Value::Bool(true)),
        ]);
        let expected = LspSettings {
            build_directory: Some("out".into()),
            configure_preset: Some("dev".into()),
            dim_inactive_branches: Some(false),
            sync_compile_commands_on_save: Some(true),
        };
        assert_eq!(LspSettings::from_json(&flat), Some(expected.clone()));
        let nested = object([("rcmake", flat)]);
        assert_eq!(LspSettings::from_json(&nested), Some(expected));
    }

    #[test]
    fn ignores_wrong_types_and_empty_text() {
        let value = object([
            ("buildDirectory", Value::string("  ")),
            ("dimInactiveBranches", Value::string("yes")),
        ]);
        assert_eq!(LspSettings::from_json(&value), Some(LspSettings::default()));
        assert_eq!(LspSettings::from_json(&Value::Null), None);
    }
}
