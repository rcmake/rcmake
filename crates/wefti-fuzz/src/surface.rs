//! The engine surfaces that the harness fuzzes (ADR-016 section 5.2).

/// One fuzzed engine surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Surface {
    /// `wefti-syntax`: parse a listfile.
    Syntax,
    /// `wefti-expr`: `${}` expansion and `if()` conditions.
    Expr,
    /// `wefti-regex`: compile and search.
    Regex,
    /// `wefti-genex`: parse and evaluate generator expressions.
    Genex,
    /// `wefti-json`: read and write.
    Json,
    /// `wefti-presets`: load a preset file graph from an in-memory host.
    Presets,
    /// `wefti-cps`: read a `.cps` document.
    Cps,
    /// `wefti-archive`: list and extract to an in-memory host.
    Archive,
    /// `wefti-base`: lexical `cmake_path` and list operations.
    Path,
    /// `wefti-syntax`: recover syntax from an editor buffer.
    Tolerant,
    /// Check the binfmt surface.
    Binfmt,
    /// Check the diagnostics surface.
    Diagnostics,
    /// Check the fortran surface.
    Fortran,
    /// Check the store-frame surface.
    StoreFrame,
}

impl Surface {
    /// All surfaces, with the original ADR-016 surfaces first.
    pub const ALL: [Self; 14] = [
        Self::Syntax,
        Self::Expr,
        Self::Regex,
        Self::Genex,
        Self::Json,
        Self::Presets,
        Self::Cps,
        Self::Archive,
        Self::Path,
        Self::Tolerant,
        Self::Binfmt,
        Self::Diagnostics,
        Self::Fortran,
        Self::StoreFrame,
    ];

    /// Command-line name of the surface.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::Expr => "expr",
            Self::Regex => "regex",
            Self::Genex => "genex",
            Self::Json => "json",
            Self::Presets => "presets",
            Self::Cps => "cps",
            Self::Archive => "archive",
            Self::Path => "path",
            Self::Tolerant => "tolerant",
            Self::Binfmt => "binfmt",
            Self::Diagnostics => "diagnostics",
            Self::Fortran => "fortran",
            Self::StoreFrame => "store-frame",
        }
    }

    /// Surface with the command-line name `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        if name == "path_list" {
            return Some(Self::Path);
        }
        Self::ALL.into_iter().find(|surface| surface.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::Surface;

    #[test]
    fn names_round_trip() {
        for surface in Surface::ALL {
            assert_eq!(Surface::from_name(surface.name()), Some(surface));
        }
        assert_eq!(Surface::from_name("path_list"), Some(Surface::Path));
        assert_eq!(Surface::from_name("SYNTAX"), None);
    }
}
