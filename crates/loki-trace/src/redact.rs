//! Redaction applied to every trace event before it touches disk.

use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const REDACTED: &str = "[REDACTED]";

/// Secret-looking tokens anywhere in a string.
static SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(",
        r"sk-[A-Za-z0-9_\-]{16,}",                // OpenAI / Anthropic / OpenRouter style
        r"|AKIA[0-9A-Z]{16}",                     // AWS access key id
        r"|gh[pousr]_[A-Za-z0-9]{20,}",           // GitHub tokens
        r"|xox[abprs]-[A-Za-z0-9\-]{10,}",        // Slack tokens
        r"|AIza[0-9A-Za-z_\-]{30,}",              // Google API keys
        r"|bearer\s+[A-Za-z0-9._\-]{10,}",        // Authorization headers
        r"|eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}", // JWT
        r")"
    ))
    .expect("secret regex")
});

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(\.[A-Za-z0-9\-]+)+").expect("email regex"));

/// Field names whose values are always secret, whatever they contain.
fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "api_key" | "apikey" | "token" | "secret" | "password" | "passwd" | "otp" | "pin"
            | "authorization" | "cookie" | "set-cookie" | "credentials"
    ) || k.ends_with("_key")
        || k.ends_with("_token")
        || k.ends_with("_secret")
        || k.ends_with("password")
}

/// Mask secrets and e-mail addresses in free text.
pub fn redact_str(s: &str) -> String {
    let s = SECRET_RE.replace_all(s, REDACTED);
    EMAIL_RE.replace_all(&s, "[EMAIL]").into_owned()
}

/// Redact a JSON value in place: secret-named fields are blanked, every
/// string is scanned for secret-looking tokens.
pub fn redact_value(v: &mut Value) {
    match v {
        Value::String(s) => {
            let r = redact_str(s);
            if r != *s {
                *s = r;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_value),
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if is_secret_key(k) && !val.is_null() {
                    *val = Value::String(REDACTED.into());
                } else {
                    redact_value(val);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_known_token_shapes() {
        let s = "key sk-or-v1-0123456789abcdef0123 and Bearer abc.def.ghi-123456 and ghp_ABCDEFGHIJKLMNOPQRSTUV";
        let r = redact_str(s);
        assert!(!r.contains("sk-or-v1"));
        assert!(!r.contains("abc.def.ghi"));
        assert!(!r.contains("ghp_"));
        assert_eq!(r.matches(REDACTED).count(), 3);
    }

    #[test]
    fn masks_emails() {
        assert_eq!(redact_str("mail ravi.k@corp.co.in now"), "mail [EMAIL] now");
    }

    #[test]
    fn blanks_secret_fields_but_keeps_token_counts() {
        let mut v = json!({
            "password": "hunter2",
            "openrouter_api_key": "abc",
            "usage": { "input_tokens": 12, "output_tokens": 30 },
            "nested": [{ "otp": "123456" }, "plain"]
        });
        redact_value(&mut v);
        assert_eq!(v["password"], REDACTED);
        assert_eq!(v["openrouter_api_key"], REDACTED);
        assert_eq!(v["usage"]["input_tokens"], 12);
        assert_eq!(v["usage"]["output_tokens"], 30);
        assert_eq!(v["nested"][0]["otp"], REDACTED);
        assert_eq!(v["nested"][1], "plain");
    }

    #[test]
    fn leaves_normal_text_alone() {
        assert_eq!(redact_str("open notepad and type hello"), "open notepad and type hello");
    }
}
