//! Core byte-string, list, truthiness, version, hash, and safety-limit primitives for Wefti.
//!
//! CMake values are arbitrary byte strings (not necessarily UTF-8), so this crate
//! re-exports [`bstr`] types and implements CMake 4.5.1's exact list splitting,
//! boolean truthiness, arbitrary-precision version comparison, cryptographic hashes,
//! and execution limits over byte slices.

#![forbid(unsafe_code)]

pub mod binfmt;
pub mod build_id;
pub mod cmdline;
pub mod codepage;
pub mod curl;
pub mod hash;
pub mod limits;
pub mod list;
pub mod list_ops;
pub mod path_lex;
pub mod permissions;
pub mod qt_resource;
pub mod secret;
pub mod shell;
pub mod sort;
mod source_date_epoch;
pub mod suggest;
pub mod truth;
pub mod unicode;
pub mod version;

pub use bstr::{BStr, BString, ByteSlice, ByteVec};
pub use limits::Limits;
pub use source_date_epoch::parse_source_date_epoch;

/// Borrow bytes for display with the same UTF-8 replacement and alignment rules as [`BString`].
#[inline(never)]
pub fn display_bytes(bytes: &[u8]) -> impl core::fmt::Display + '_ {
    DisplayBytes(BStr::new(bytes))
}

struct DisplayBytes<'a>(&'a BStr);

impl core::fmt::Display for DisplayBytes<'_> {
    #[inline(never)]
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(self.0, formatter)
    }
}

/// Target CMake version implemented by Wefti (`4.5.1`).
pub const CMAKE_VERSION_STR: &str = "4.5.1";

/// Target CMake major version (`4`).
pub const CMAKE_VERSION_MAJOR: u16 = 4;

/// Target CMake minor version (`5`).
pub const CMAKE_VERSION_MINOR: u16 = 5;

/// Target CMake patch version (`1`).
pub const CMAKE_VERSION_PATCH: u16 = 1;

/// Fold a CMake command name to ASCII lowercase, matching CMake's case-insensitive
/// command dispatch while preserving non-ASCII bytes unchanged.
#[must_use]
pub fn fold_command_name(name: &[u8]) -> BString {
    let mut out = Vec::with_capacity(name.len());
    for &b in name {
        out.push(b.to_ascii_lowercase());
    }
    BString::from(out)
}

#[cfg(test)]
mod tests {
    use super::{BString, display_bytes};

    #[test]
    fn display_bytes_matches_bstring() {
        let cases: [(&[u8], &str); 2] = [("été".as_bytes(), "été"), (b"a\xffb", "a\u{fffd}b")];
        for (bytes, expected) in cases {
            let borrowed = display_bytes(bytes);
            let owned = BString::from(bytes);
            assert_eq!(borrowed.to_string(), expected);
            assert_eq!(borrowed.to_string(), owned.to_string());
            assert_eq!(format!("{borrowed:>8}"), format!("{owned:>8}"));
            assert_eq!(format!("{borrowed:*^8}"), format!("{owned:*^8}"));
            assert_eq!(format!("{borrowed:<8}"), format!("{owned:<8}"));
        }
    }
}
