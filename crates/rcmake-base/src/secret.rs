// SPDX-License-Identifier: MIT OR Apache-2.0

//! Heuristic classification of sensitive variable names and secret-bearing values.
//!
//! Shared across redaction paths (presets, execution logs) and persistent cache
//! admission gates (`Domain::PreludeV1`) so credentials are never leaked to output
//! or persisted to shared disk caches.

/// Return whether `name` looks like a credential, token, password, or private key name
/// (for example `API_KEY`, `DB_PASSWORD`, `AUTH_TOKEN`, `clientSecret`, or `accessToken`).
#[must_use]
pub fn is_sensitive_name(name: &[u8]) -> bool {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for (idx, &byte) in name.iter().enumerate() {
        if !byte.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let is_upper = byte.is_ascii_uppercase();
        let prev_lower = idx
            .checked_sub(1)
            .and_then(|i| name.get(i))
            .is_some_and(u8::is_ascii_lowercase);
        let prev_upper = idx
            .checked_sub(1)
            .and_then(|i| name.get(i))
            .is_some_and(u8::is_ascii_uppercase);
        let next_lower = name.get(idx + 1).is_some_and(u8::is_ascii_lowercase);
        if is_upper && !current.is_empty() && (prev_lower || (prev_upper && next_lower)) {
            words.push(std::mem::take(&mut current));
        }
        current.push(char::from(byte.to_ascii_lowercase()));
    }
    if !current.is_empty() {
        words.push(current);
    }

    for word in &words {
        if matches!(
            word.as_str(),
            "token"
                | "tokens"
                | "secret"
                | "secrets"
                | "password"
                | "passwords"
                | "passwd"
                | "passphrase"
                | "auth"
                | "authorization"
                | "credential"
                | "credentials"
                | "creds"
                | "cookie"
                | "cookies"
                | "apikey"
                | "privkey"
                | "privatekey"
                | "accesskey"
                | "signingkey"
                | "bearer"
                | "jwt"
                | "pat"
                | "oauth"
        ) {
            return true;
        }
    }
    for pair in words.windows(2) {
        if let [first, second] = pair
            && matches!(
                (first.as_str(), second.as_str()),
                ("api", "key" | "keys")
                    | ("private", "key" | "keys")
                    | ("access", "key" | "keys")
                    | ("auth", "key" | "keys")
                    | ("signing", "key" | "keys")
                    | ("client", "key" | "keys")
                    | ("master", "key" | "keys")
                    | ("encryption", "key" | "keys")
                    | ("ssh", "key" | "keys")
                    | ("gpg", "key" | "keys")
                    | ("tls", "key" | "keys")
                    | ("ssl", "key" | "keys")
            )
        {
            return true;
        }
    }
    false
}

/// Return whether `value` appears to contain a secret, credential, private key block,
/// bearer/API token, or an embedded sensitive `-D<NAME>=<VALUE>` / `<NAME>=<VALUE>` pair.
#[must_use]
pub fn contains_sensitive_value(value: &[u8]) -> bool {
    if value.is_empty() {
        return false;
    }
    if contains_pem_private_key(value) || contains_bearer_header(value) {
        return true;
    }
    for token in value.split(|&b| b.is_ascii_whitespace() || b == b';') {
        let token = trim_quotes(token);
        if token.is_empty() {
            continue;
        }
        if looks_like_known_token(token) {
            return true;
        }
        let assign = token
            .strip_prefix(b"-D")
            .or_else(|| token.strip_prefix(b"/D"))
            .unwrap_or(token);
        if let Some(eq) = assign.iter().position(|&b| b == b'=') {
            let lhs = assign.get(..eq).unwrap_or_default();
            let rhs = trim_quotes(assign.get(eq + 1..).unwrap_or_default());
            if !rhs.is_empty() {
                let lhs_name = lhs.split(|&b| b == b':').next().unwrap_or(lhs);
                if is_sensitive_name(lhs_name) || looks_like_known_token(rhs) {
                    return true;
                }
            }
        }
    }
    false
}

fn trim_quotes(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes
        .strip_prefix(b"\"")
        .or_else(|| bytes.strip_prefix(b"'"))
    {
        bytes = rest;
    }
    while let Some(rest) = bytes
        .strip_suffix(b"\"")
        .or_else(|| bytes.strip_suffix(b"'"))
    {
        bytes = rest;
    }
    bytes
}

fn contains_pem_private_key(value: &[u8]) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.windows(11).any(|w| w == b"-----begin ")
        && lower.windows(16).any(|w| w == b"private key-----")
}

fn contains_bearer_header(value: &[u8]) -> bool {
    let lower = value.to_ascii_lowercase();
    for (idx, window) in lower.windows(7).enumerate() {
        if window == b"bearer " {
            let boundary = idx == 0
                || lower
                    .get(idx - 1)
                    .is_some_and(|&b| !b.is_ascii_alphanumeric() && b != b'_');
            if boundary
                && lower
                    .get(idx + 7..)
                    .is_some_and(|rest| rest.first().is_some_and(|b| !b.is_ascii_whitespace()))
            {
                return true;
            }
        }
    }
    false
}

fn looks_like_known_token(token: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"ghp_",
        b"gho_",
        b"ghu_",
        b"ghs_",
        b"ghr_",
        b"github_pat_",
        b"glpat-",
        b"xoxb-",
        b"xoxp-",
        b"xoxa-",
        b"xoxr-",
    ];
    if PREFIXES
        .iter()
        .any(|prefix| token.len() > prefix.len() + 3 && token.starts_with(prefix))
    {
        return true;
    }
    // AWS access key IDs (`AKIA` / `ASIA` + 16 uppercase alphanumeric chars).
    token.len() == 20
        && (token.starts_with(b"AKIA") || token.starts_with(b"ASIA"))
        && token.get(4..).is_some_and(|rest| {
            rest.iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_names_cover_snake_and_camel_case_without_false_positives() {
        for sensitive in [
            b"API_KEY".as_slice(),
            b"MY_API_KEY",
            b"DB_PASSWORD",
            b"dbPassword",
            b"CI_TOKEN",
            b"accessToken",
            b"AWS_SECRET_ACCESS_KEY",
            b"clientSecret",
            b"PRIVATE_KEY",
            b"OAUTH_CREDENTIAL",
            b"RCMAKE_CACHE_REMOTE_TOKEN",
            b"GITHUB_PAT",
        ] {
            assert!(
                is_sensitive_name(sensitive),
                "expected sensitive: {}",
                String::from_utf8_lossy(sensitive)
            );
        }
        for safe in [
            b"CMAKE_C_FLAGS".as_slice(),
            b"CMAKE_MODULE_PATH",
            b"CMAKE_SYSTEM_NAME",
            b"CMAKE_OSX_SYSROOT",
            b"CMAKE_AUTHOR_WARNING",
            b"enableKeyboard",
            b"useSsl",
            b"buildSharedLibs",
            b"PATH",
            b"CC",
            b"CFLAGS",
        ] {
            assert!(
                !is_sensitive_name(safe),
                "unexpected false positive: {}",
                String::from_utf8_lossy(safe)
            );
        }
    }

    #[test]
    fn sensitive_values_catch_embedded_defines_tokens_and_pem_blocks() {
        assert!(contains_sensitive_value(b"-O2 -DAPI_KEY=supersecret"));
        assert!(contains_sensitive_value(
            b"Authorization: Bearer eyJhbGciOiJIUzI1NiJ9"
        ));
        assert!(contains_sensitive_value(b"ghp_1234567890abcdef1234"));
        assert!(contains_sensitive_value(b"AKIAIOSFODNN7EXAMPLE"));
        assert!(contains_sensitive_value(
            b"-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
        ));
        assert!(!contains_sensitive_value(
            b"-O2 -Wall -DFOO=1 -I/usr/local/include"
        ));
        assert!(!contains_sensitive_value(
            b"/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
        ));
    }
}
