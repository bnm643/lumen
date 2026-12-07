// SPDX-License-Identifier: Apache-2.0

//! Best-effort scrubber for logs and status lines.
//!
//! Lumen never prints the credential it reads from the environment. This pass
//! still runs on text that came from a harness, in case that process echoed one.

const ASSIGNMENT_KEYS: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "token",
    "secret",
    "authorization",
    "passwd",
    "password",
];

pub fn redact(input: &str) -> String {
    redact_assignments(&redact_sk(&redact_bearer(input)))
}

fn redact_bearer(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut rest = 0;
    while let Some(rel) = lower[rest..].find("bearer") {
        let start = rest + rel;
        let after = start + "bearer".len();
        let boundary = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let spaced = after < bytes.len() && bytes[after].is_ascii_whitespace();
        if boundary && spaced {
            out.push_str(&input[rest..start]);
            out.push_str("[redacted]");
            let mut i = after;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            rest = i;
            continue;
        }
        let step = input[start..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
        out.push_str(&input[rest..start + step]);
        rest = start + step;
    }
    out.push_str(&input[rest..]);
    out
}

fn redact_sk(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let prefixed = bytes[i..].starts_with(b"sk-") || bytes[i..].starts_with(b"sk_");
        if prefixed {
            let begin = i;
            i += 3;
            let token = i;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i - token >= 8 {
                out.push_str("[redacted]");
            } else {
                out.push_str(&input[begin..i]);
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_assignments(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let original = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut consumed = false;
        for key in ASSIGNMENT_KEYS {
            let key_bytes = key.as_bytes();
            if !bytes[i..].starts_with(key_bytes) {
                continue;
            }
            let after = i + key_bytes.len();
            let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if !boundary {
                continue;
            }
            let mut j = after;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || (bytes[j] != b':' && bytes[j] != b'=') {
                continue;
            }
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let value_start = j;
            while j < bytes.len()
                && !original[j].is_ascii_whitespace()
                && original[j] != b','
                && original[j] != b';'
            {
                j += 1;
            }
            if j > value_start {
                out.push_str(&input[i..after]);
                out.push_str("=[redacted]");
                i = j;
                consumed = true;
                break;
            }
        }
        if consumed {
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn hides_bearer_tokens_and_assignments() {
        let bearer = redact("Authorization: Bearer supersecretvalue");
        assert!(!bearer.to_ascii_lowercase().contains("supersecret"));
        assert!(bearer.contains("[redacted]"));

        let assigned = redact("api_key = supersecretvalue");
        assert!(!assigned.contains("supersecret"));
        assert!(assigned.contains("[redacted]"));

        let prefixed = redact("saw sk-abcDEF123456 in a log");
        assert!(!prefixed.contains("abcDEF"));
        assert!(prefixed.contains("[redacted]"));
    }
}
