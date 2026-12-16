//! Deterministic JSON: object keys sorted at every level, no whitespace.
//! Independent of serde_json's map ordering features.

use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write(v, &mut out);
    out
}

fn write(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                write(&m[*k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// Hash binding capability name, version and canonical arguments.
pub fn args_hash(capability: &str, version: u32, canonical: &str) -> String {
    let mut h = Sha256::new();
    h.update(capability.as_bytes());
    h.update(b"@");
    h.update(version.to_string().as_bytes());
    h.update(b"|");
    h.update(canonical.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sorts_nested_keys() {
        assert_eq!(canonical_json(&json!({ "b": 1, "a": { "d": [1, { "z": 0, "y": 1 }], "c": null } })), r#"{"a":{"c":null,"d":[1,{"y":1,"z":0}]},"b":1}"#);
    }

    #[test]
    fn hash_binds_capability_and_version() {
        assert_ne!(args_hash("a", 1, "{}"), args_hash("b", 1, "{}"));
        assert_ne!(args_hash("a", 1, "{}"), args_hash("a", 2, "{}"));
    }
}
