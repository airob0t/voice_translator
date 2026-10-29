use sha2::{Digest, Sha256};

/// Hash-truncate identifier exactly like Go `redactIdentifier`:
/// `prefix_` + first 4 bytes of sha256, hex.
/// If already redacted (e.g. `sess_abcdef01`), return lowercased as-is.
pub fn redact_identifier(value: &str, prefix: &str) -> String {
    let trimmed = value.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return format!("{prefix}_redacted");
    }
    if is_already_redacted(trimmed, prefix) {
        return trimmed.to_ascii_lowercase();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(prefix.len() + 1 + 8);
    out.push_str(prefix);
    out.push('_');
    for b in &digest[..4] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn is_already_redacted(value: &str, prefix: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower == format!("{prefix}_redacted") {
        return true;
    }
    let needle = format!("{prefix}_");
    let Some(suffix) = lower.strip_prefix(&needle) else {
        return false;
    };
    if suffix.len() != 8 {
        return false;
    }
    suffix.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn redact_session_id(id: &str) -> String {
    redact_identifier(id, "sess")
}

pub fn redact_connection_id(id: &str) -> String {
    redact_identifier(id, "conn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_returns_redacted_marker() {
        assert_eq!(redact_session_id(""), "sess_redacted");
        assert_eq!(redact_connection_id(""), "conn_redacted");
    }

    #[test]
    fn produces_eight_hex_chars() {
        let out = redact_session_id("foobar");
        assert!(out.starts_with("sess_"));
        assert_eq!(out.len(), "sess_".len() + 8);
        let suffix = &out["sess_".len()..];
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn already_redacted_passthrough() {
        assert_eq!(redact_session_id("sess_DEADBEEF"), "sess_deadbeef");
        assert_eq!(redact_session_id("sess_redacted"), "sess_redacted");
    }

    #[test]
    fn strips_outer_quotes_and_whitespace() {
        // Mirrors Go: TrimSpace then Trim("\"'"). Inner whitespace is preserved.
        let a = redact_session_id("  \"foo\"  ");
        let b = redact_session_id("foo");
        assert_eq!(a, b);
    }

    #[test]
    fn deterministic() {
        assert_eq!(redact_session_id("abc"), redact_session_id("abc"));
    }
}
