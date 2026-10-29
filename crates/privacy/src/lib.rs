#![forbid(unsafe_code)]

//! Log sanitizer: redacts auth credentials, model names + session/connection
//! identifiers. Structural passes are a direct port of Go `privacy_sanitize.go`
//! (keep those regex sources verbatim); the credential passes are an additional
//! defense-in-depth layer on top of the port.

use std::borrow::Cow;

pub mod hash;
pub mod patterns;

pub fn sanitize(text: &str) -> Cow<'_, str> {
    if text.is_empty() {
        return Cow::Borrowed(text);
    }

    // Credentials first, so tokens are gone before the structural passes run.
    let s = patterns::redact_bearer(text);
    let s = patterns::redact_jwt(&s);
    let s = patterns::redact_email(&s);
    // Then the Go-compatible passes: session paren → session kv → connection kv → model alias.
    let s = patterns::redact_session_paren(&s);
    let s = patterns::redact_session_kv(&s);
    let s = patterns::redact_connection_kv(&s);
    let s = patterns::public_model_alias(&s);
    Cow::Owned(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_passthrough() {
        assert_eq!(sanitize(""), "");
    }

    #[test]
    fn passthrough_when_nothing_matches() {
        assert_eq!(sanitize("hello world"), "hello world");
    }

    #[test]
    fn sanitize_strips_credentials_end_to_end() {
        let raw =
            "login a.b@example.com Authorization: Bearer eyJh.eyJp.sig stray eyJaaa.bbb.ccc_-";
        let out = sanitize(raw);
        assert!(!out.contains("a.b@example.com"), "email leaked: {out}");
        assert!(!out.contains("eyJh.eyJp.sig"), "bearer token leaked: {out}");
        assert!(!out.contains("eyJaaa.bbb.ccc"), "jwt leaked: {out}");
        assert!(out.contains("[REDACTED_EMAIL]"));
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("[REDACTED_JWT]"));
    }
}
