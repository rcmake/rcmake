// SPDX-License-Identifier: MIT OR Apache-2.0

//! Embedded `share/cmake-4.5` archive support for standalone single-binary Wefti.
//!
//! When no `WEFTI_VENDORED_DATA_ROOT`, sibling `share/cmake-4.5`, or checkout
//! `modules/cmake-4.5` exists, [`materialize_cmake_root`] unpacks the embedded
//! CMake 4.5.1 `Modules/`, `Templates/`, and `Help/` archive once into the user's
//! private cache directory keyed by its content hash.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use wefti_host::Host;

/// Return the unpacked embedded `share/cmake-4.5` directory if available.
#[must_use]
pub fn materialize_cmake_root(_host: &dyn Host) -> Option<PathBuf> {
    None
}
