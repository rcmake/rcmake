// SPDX-License-Identifier: MIT OR Apache-2.0

use sha2::{Digest as _, Sha256};
use wefti_host::Host;
use wefti_json::{ToJson, write_compact};

use crate::{Digest, InputStamp};

/// Evidence required before a remote entry can be used.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RemoteTrust {
    /// Require an identical, independently produced local entry frame.
    #[default]
    Pinned,
    /// Trust the repository scope of GitHub Actions Cache.
    Scoped,
    /// Require a valid HMAC-SHA256 tag from a writer that has the shared key.
    Signed,
}

impl RemoteTrust {
    /// Return the name used in environment settings and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::Scoped => "scoped",
            Self::Signed => "signed",
        }
    }
}

/// Compute the HMAC-SHA256 message authentication code for `data`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let hashed;
    let key = if key.len() > 64 {
        hashed = Sha256::digest(key);
        hashed.as_slice()
    } else {
        key
    };
    let pad = |byte| {
        let mut block = [byte; 64];
        for (dst, src) in block.iter_mut().zip(key) {
            *dst ^= src;
        }
        block
    };
    let mut inner = Sha256::new();
    inner.update(pad(0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(pad(0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Compare two tags without stopping at the first differing byte.
pub fn tags_equal(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut difference = 0;
    for (&a, &b) in left.iter().zip(right) {
        difference |= std::hint::black_box(a ^ b);
    }
    difference == 0
}

/// Compute a tag for a content key, the SHA-256 of its entry frame, and its input trace.
pub fn entry_tag(secret: &[u8], key: Digest, entry: Digest, trace: &[InputStamp]) -> Digest {
    let trace = Digest::hash(write_compact(&trace.to_json()).as_slice());
    let mut message = Vec::with_capacity(96);
    for digest in [key, entry, trace] {
        message.extend_from_slice(digest.as_bytes());
    }
    Digest::from_bytes(hmac_sha256(secret, &message))
}

pub(super) fn signing_key(host: &dyn Host) -> Option<wefti_base::BString> {
    host.env_get(b"WEFTI_CACHE_REMOTE_KEY")
        .filter(|key| !key.is_empty() && key.len() <= super::MAX_AUTH_BYTES)
}

#[test]
fn rfc_4231_sha256() -> Result<(), Box<dyn std::error::Error>> {
    for (key, input, expected) in [
        (
            vec![0x0b; 20],
            b"Hi There".as_slice(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe".to_vec(),
            b"what do ya want for nothing?",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            vec![0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
    ] {
        let tag = hmac_sha256(&key, input);
        let expected = Digest::from_hex(expected).ok_or("Invalid fixture tag.")?;
        assert!(tags_equal(&tag, expected.as_bytes()));
        assert!(!tags_equal(&tag, &[0; 32]));
    }
    Ok(())
}
