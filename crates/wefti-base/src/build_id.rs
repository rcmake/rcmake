// SPDX-License-Identifier: MIT OR Apache-2.0

//! Compile-time build identity registration for zero-cost executable fingerprinting.
//!
//! Incremental configure replay needs a cryptographic digest of the running Wefti
//! engine so journals from an earlier build are never replayed by a newer binary.
//! Reading and hashing the executable from disk on every invocation costs 100-200 ms.
//! Instead, the native CLI registers its deterministic compile-time SHA-256 identity
//! at process startup; in-memory `PureHost` tests leave it unset so they continue to
//! exercise the on-disk executable-hashing invalidation paths.

use std::sync::OnceLock;

static BUILD_IDENTITY: OnceLock<[u8; 32]> = OnceLock::new();

/// Register the deterministic 32-byte build identity for this process.
///
/// Subsequent calls are ignored once an identity is registered.
pub fn register_build_identity(digest: [u8; 32]) {
    let _ = BUILD_IDENTITY.set(digest);
}

/// Return the registered compile-time build identity, if set by the binary entry point.
#[must_use]
pub fn build_identity() -> Option<[u8; 32]> {
    BUILD_IDENTITY.get().copied()
}
