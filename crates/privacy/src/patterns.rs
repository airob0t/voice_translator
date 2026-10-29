use once_cell::sync::Lazy;
use regex::Regex;

use crate::hash::{redact_connection_id, redact_session_id};

// Mirror Go `privacy_sanitize.go` regex sources exactly.
static QWEN_MODEL_PHRASE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)qwen[0-9a-z_-]*\s*(模型|model)").unwrap());
static DOUBAO_MODEL_PHRASE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)doubao\s*(模型|model)").unwrap());
static QWEN_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)qwen[0-9a-z_-]*").unwrap());
static DOUBAO_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)doubao").unwrap());
static SESSION_PAREN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)Session\s*\(\s*ID\s*=\s*([^\)\s]+)\s*\)").unwrap());
static SESSION_KV: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(session_id|sessionid|session)\b(\s*[:=]\s*)([^\s,\)\]]+)").unwrap()
});
static CONNECTION_KV: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(connection_id|connectionid|connection)\b(\s*[:=]\s*)([^\s,\)\]]+)").unwrap()
});

// Credential redaction (beyond the Go port): auth tokens and emails must never
// reach logs even if a future log statement embeds them.
static BEARER_TOKEN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]+").unwrap());
static JWT_TOKEN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+").unwrap());
static EMAIL: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap());

pub fn public_model_alias(text: &str) -> String {
    let s = QWEN_MODEL_PHRASE.replace_all(text, "模型一");
    let s = DOUBAO_MODEL_PHRASE.replace_all(&s, "模型二");
    let s = QWEN_NAME.replace_all(&s, "模型一");
    let s = DOUBAO_NAME.replace_all(&s, "模型二");
    s.into_owned()
}

pub fn redact_session_paren(text: &str) -> String {
    SESSION_PAREN
        .replace_all(text, |caps: &regex::Captures<'_>| {
            format!("Session (ID={})", redact_session_id(&caps[1]))
        })
        .into_owned()
}

pub fn redact_session_kv(text: &str) -> String {
    SESSION_KV
        .replace_all(text, |caps: &regex::Captures<'_>| {
            format!("{}{}{}", &caps[1], &caps[2], redact_session_id(&caps[3]))
        })
        .into_owned()
}

pub fn redact_connection_kv(text: &str) -> String {
    CONNECTION_KV
        .replace_all(text, |caps: &regex::Captures<'_>| {
            format!("{}{}{}", &caps[1], &caps[2], redact_connection_id(&caps[3]))
        })
        .into_owned()
}

pub fn redact_bearer(text: &str) -> String {
    BEARER_TOKEN
        .replace_all(text, "${1}[REDACTED]")
        .into_owned()
}

pub fn redact_jwt(text: &str) -> String {
    JWT_TOKEN.replace_all(text, "[REDACTED_JWT]").into_owned()
}

pub fn redact_email(text: &str) -> String {
    EMAIL.replace_all(text, "[REDACTED_EMAIL]").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sanitize;

    #[test]
    fn replaces_qwen_model_phrase() {
        assert_eq!(public_model_alias("Qwen 模型 ready"), "模型一 ready");
        assert_eq!(public_model_alias("qwen3-flash model"), "模型一");
    }

    #[test]
    fn replaces_doubao_name() {
        assert_eq!(public_model_alias("doubao says hi"), "模型二 says hi");
        assert_eq!(public_model_alias("DOUBAO_KEY"), "模型二_KEY");
    }

    #[test]
    fn hashes_session_paren() {
        let out = redact_session_paren("Session(ID=abc-123) done");
        assert!(out.starts_with("Session (ID=sess_"));
        assert!(out.ends_with(") done"));
    }

    #[test]
    fn hashes_session_kv() {
        let out = redact_session_kv("session_id=xyz, other=1");
        assert!(out.contains("session_id=sess_"));
        assert!(out.ends_with(", other=1"));
    }

    #[test]
    fn hashes_connection_kv() {
        let out = redact_connection_kv("connection: a1b2");
        assert!(out.contains("connection: conn_"));
    }

    #[test]
    fn end_to_end_combines_all_passes() {
        let raw = "Qwen session_id=secret123 connection=foo";
        let out = sanitize(raw);
        assert!(!out.contains("Qwen"));
        assert!(!out.contains("secret123"));
        assert!(!out.contains("foo"));
        assert!(out.contains("模型一"));
        assert!(out.contains("session_id=sess_"));
        assert!(out.contains("connection=conn_"));
    }

    #[test]
    fn idempotent_for_already_redacted() {
        let once = sanitize("session_id=abc").into_owned();
        let twice = sanitize(&once).into_owned();
        assert_eq!(once, twice);
    }

    #[test]
    fn redacts_bearer_token_keeping_prefix() {
        assert_eq!(
            redact_bearer("Authorization: Bearer eyJabc.def123.ghi_-"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(redact_bearer("bearer XYZ123"), "bearer [REDACTED]");
    }

    #[test]
    fn redacts_standalone_jwt() {
        assert_eq!(
            redact_jwt("token=eyJhbGci.eyJzdWIi.sig_-PART here"),
            "token=[REDACTED_JWT] here"
        );
    }

    #[test]
    fn redacts_email_address() {
        assert_eq!(
            redact_email("login failed for a.b+x@example.com today"),
            "login failed for [REDACTED_EMAIL] today"
        );
    }

    #[test]
    fn credential_redaction_is_idempotent() {
        let once = sanitize("Bearer eyJa.b.c for u@x.com").into_owned();
        let twice = sanitize(&once).into_owned();
        assert_eq!(once, twice);
    }
}
