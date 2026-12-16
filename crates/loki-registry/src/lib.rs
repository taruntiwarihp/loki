//! Capability registry (PLAN.md §7a).
//!
//! Every tool Loki can use is a `Capability` with a fixed `CapabilitySpec`:
//! typed parameters, a risk level set in code, timeout and retry policy.
//! Model output is never executed directly: arguments are validated and
//! canonicalised here first, and the canonical form is what gets hashed,
//! approved and executed.

mod canonical;

pub use canonical::{args_hash, canonical_json};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// Risk level, fixed in code. Nothing at runtime (model, memory, web or
/// screen text) can change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Risk {
    /// Read-only.
    R0,
    /// Local and reversible (open app, type, scroll).
    R1,
    /// Local, hard to undo (move/overwrite files).
    R2,
    /// External or irreversible (send, delete, post, settings). Needs approval.
    R3,
    /// Money, credentials, shutdown. Needs approval and an exact read-back.
    R4,
}

impl Risk {
    pub fn needs_approval(self) -> bool {
        self >= Risk::R3
    }
    pub fn needs_readback(self) -> bool {
        self == Risk::R4
    }
}

impl fmt::Display for Risk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    Text,
    Int,
    Bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    pub kind: ParamKind,
    pub required: bool,
    /// Max characters for text.
    pub max_len: Option<usize>,
    pub description: String,
}

impl Param {
    pub fn text(name: &str, description: &str, max_len: usize) -> Self {
        Self { name: name.into(), kind: ParamKind::Text, required: true, max_len: Some(max_len), description: description.into() }
    }
    pub fn int(name: &str, description: &str) -> Self {
        Self { name: name.into(), kind: ParamKind::Int, required: true, max_len: None, description: description.into() }
    }
    pub fn boolean(name: &str, description: &str) -> Self {
        Self { name: name.into(), kind: ParamKind::Bool, required: true, max_len: None, description: description.into() }
    }
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Total attempts, including the first.
    pub max_attempts: u32,
    pub backoff_ms: u64,
}

impl RetryPolicy {
    pub const NONE: RetryPolicy = RetryPolicy { max_attempts: 1, backoff_ms: 0 };
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitySpec {
    pub name: String,
    pub version: u32,
    pub description: String,
    pub risk: Risk,
    pub params: Vec<Param>,
    pub timeout_ms: u64,
    pub retry: RetryPolicy,
    /// Needs network.
    pub online: bool,
    /// Parameter holding the recipient / destination, shown in approvals.
    pub target_param: Option<String>,
}

/// Arguments after validation: canonical JSON and its hash.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidArgs {
    pub value: Value,
    pub json: String,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    NotAnObject,
    Unknown(String),
    Missing(String),
    WrongType { param: String, expected: ParamKind },
    TooLong { param: String, max: usize },
    Empty(String),
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject => write!(f, "arguments must be a JSON object"),
            Self::Unknown(p) => write!(f, "unknown argument '{p}'"),
            Self::Missing(p) => write!(f, "missing required argument '{p}'"),
            Self::WrongType { param, expected } => write!(f, "argument '{param}' must be {expected:?}"),
            Self::TooLong { param, max } => write!(f, "argument '{param}' is longer than {max} characters"),
            Self::Empty(p) => write!(f, "argument '{p}' is empty"),
        }
    }
}

impl std::error::Error for ValidationError {}

impl CapabilitySpec {
    /// Validate and canonicalise arguments. Text is trimmed and line endings
    /// normalised, unknown fields are rejected, keys are sorted.
    pub fn validate(&self, args: &Value) -> Result<ValidArgs, ValidationError> {
        let empty = Map::new();
        let obj = match args {
            Value::Object(o) => o,
            Value::Null if self.params.iter().all(|p| !p.required) => &empty,
            _ => return Err(ValidationError::NotAnObject),
        };
        for k in obj.keys() {
            if !self.params.iter().any(|p| &p.name == k) {
                return Err(ValidationError::Unknown(k.clone()));
            }
        }
        let mut out = Map::new();
        for p in &self.params {
            let Some(v) = obj.get(&p.name).filter(|v| !v.is_null()) else {
                if p.required {
                    return Err(ValidationError::Missing(p.name.clone()));
                }
                continue;
            };
            let wrong = || ValidationError::WrongType { param: p.name.clone(), expected: p.kind };
            let canon = match p.kind {
                ParamKind::Text => {
                    let s = v.as_str().ok_or_else(wrong)?;
                    let s = s.replace("\r\n", "\n").trim().to_string();
                    if s.is_empty() && p.required {
                        return Err(ValidationError::Empty(p.name.clone()));
                    }
                    if let Some(max) = p.max_len {
                        if s.chars().count() > max {
                            return Err(ValidationError::TooLong { param: p.name.clone(), max });
                        }
                    }
                    Value::String(s)
                }
                ParamKind::Int => Value::from(v.as_i64().ok_or_else(wrong)?),
                ParamKind::Bool => Value::Bool(v.as_bool().ok_or_else(wrong)?),
            };
            out.insert(p.name.clone(), canon);
        }
        let value = Value::Object(out);
        let json = canonical_json(&value);
        let hash = args_hash(&self.name, self.version, &json);
        Ok(ValidArgs { value, json, hash })
    }

    /// Exact human-readable description of an action, for approval prompts.
    pub fn preview(&self, args: &ValidArgs) -> String {
        let mut parts = Vec::new();
        if let Some(t) = &self.target_param {
            if let Some(v) = args.value.get(t) {
                parts.push(format!("{t}: {}", show(v)));
            }
        }
        if let Value::Object(m) = &args.value {
            for (k, v) in m {
                if Some(k) != self.target_param.as_ref() {
                    parts.push(format!("{k}: {}", show(v)));
                }
            }
        }
        format!("{} [{}] — {}", self.name, self.risk, parts.join(" · "))
    }

    /// Tool description for the model (it can only pick from these).
    pub fn tool_json(&self) -> Value {
        let mut props = Map::new();
        let mut required = Vec::new();
        for p in &self.params {
            let ty = match p.kind {
                ParamKind::Text => "string",
                ParamKind::Int => "integer",
                ParamKind::Bool => "boolean",
            };
            props.insert(p.name.clone(), serde_json::json!({ "type": ty, "description": p.description }));
            if p.required {
                required.push(Value::String(p.name.clone()));
            }
        }
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "parameters": { "type": "object", "properties": props, "required": required, "additionalProperties": false }
        })
    }
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{s}\""),
        other => other.to_string(),
    }
}

/// Honest end state of an action (PLAN.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultState {
    /// Completed and verified.
    Verified,
    /// Handed off to another app; the rest is up to the user.
    HandedOff,
    /// Submitted; external completion not verified.
    SubmittedUnverified,
    Failed,
    /// Loki cannot tell whether it happened.
    Unknown,
}

impl ResultState {
    pub fn is_success(self) -> bool {
        matches!(self, Self::Verified | Self::HandedOff | Self::SubmittedUnverified)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub state: ResultState,
    pub summary: String,
    /// Safe to try again (only meaningful for `Failed`).
    pub retryable: bool,
}

impl Outcome {
    pub fn verified(summary: impl Into<String>) -> Self {
        Self { state: ResultState::Verified, summary: summary.into(), retryable: false }
    }
    pub fn failed(summary: impl Into<String>, retryable: bool) -> Self {
        Self { state: ResultState::Failed, summary: summary.into(), retryable }
    }
    pub fn unknown(summary: impl Into<String>) -> Self {
        Self { state: ResultState::Unknown, summary: summary.into(), retryable: false }
    }
}

/// Result of checking whether an uncertain action actually happened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reconciled {
    /// It happened.
    Done { outcome: Outcome },
    /// It definitely did not happen: safe to retry.
    NotDone,
    /// Still can't tell: hand back to the user.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct ExecCtx {
    pub task_id: String,
    pub step_id: String,
    pub idempotency_key: String,
    pub attempt: u32,
}

#[async_trait]
pub trait Capability: Send + Sync {
    fn spec(&self) -> &CapabilitySpec;

    /// Perform the action with already-validated, canonical arguments.
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome;

    /// Check whether an interrupted or timed-out action happened.
    /// Default: we can't tell.
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::Unknown
    }
}

#[derive(Default, Clone)]
pub struct Registry {
    caps: BTreeMap<String, Arc<dyn Capability>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, cap: Arc<dyn Capability>) -> anyhow::Result<()> {
        let name = cap.spec().name.clone();
        anyhow::ensure!(!self.caps.contains_key(&name), "capability '{name}' registered twice");
        self.caps.insert(name, cap);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Capability>> {
        self.caps.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<CapabilitySpec> {
        self.caps.values().map(|c| c.spec().clone()).collect()
    }

    /// Capabilities the model may see for a task: at most `max_risk`, and
    /// only the named ones when a list is given.
    pub fn allowed(&self, max_risk: Risk, only: Option<&[&str]>) -> Vec<CapabilitySpec> {
        self.caps
            .values()
            .map(|c| c.spec())
            .filter(|s| s.risk <= max_risk)
            .filter(|s| only.is_none_or(|names| names.contains(&s.name.as_str())))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn send_spec() -> CapabilitySpec {
        CapabilitySpec {
            name: "comms.message.send".into(),
            version: 1,
            description: "Send a message".into(),
            risk: Risk::R3,
            params: vec![Param::text("to", "recipient", 100), Param::text("text", "body", 1000), Param::boolean("urgent", "flag").optional()],
            timeout_ms: 5000,
            retry: RetryPolicy::NONE,
            online: true,
            target_param: Some("to".into()),
        }
    }

    #[test]
    fn canonical_hash_ignores_key_order_and_whitespace() {
        let s = send_spec();
        let a = s.validate(&json!({ "to": "Ravi", "text": "  hi\r\nthere " })).unwrap();
        let b = s.validate(&json!({ "text": "hi\nthere", "to": "Ravi" })).unwrap();
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.json, r#"{"text":"hi\nthere","to":"Ravi"}"#);
    }

    #[test]
    fn any_material_change_changes_hash() {
        let s = send_spec();
        let a = s.validate(&json!({ "to": "Ravi", "text": "hi" })).unwrap();
        let b = s.validate(&json!({ "to": "Rahul", "text": "hi" })).unwrap();
        let c = s.validate(&json!({ "to": "Ravi", "text": "hi!" })).unwrap();
        assert_ne!(a.hash, b.hash);
        assert_ne!(a.hash, c.hash);
    }

    #[test]
    fn rejects_bad_args() {
        let s = send_spec();
        assert_eq!(s.validate(&json!("x")), Err(ValidationError::NotAnObject));
        assert_eq!(s.validate(&json!({ "to": "a" })), Err(ValidationError::Missing("text".into())));
        assert_eq!(s.validate(&json!({ "to": "a", "text": "b", "cc": "x" })), Err(ValidationError::Unknown("cc".into())));
        assert!(matches!(s.validate(&json!({ "to": 5, "text": "b" })), Err(ValidationError::WrongType { .. })));
        assert_eq!(s.validate(&json!({ "to": "   ", "text": "b" })), Err(ValidationError::Empty("to".into())));
        let long = "x".repeat(101);
        assert!(matches!(s.validate(&json!({ "to": long, "text": "b" })), Err(ValidationError::TooLong { .. })));
    }

    #[test]
    fn preview_shows_target_first() {
        let s = send_spec();
        let v = s.validate(&json!({ "text": "hi", "to": "Ravi" })).unwrap();
        assert_eq!(s.preview(&v), "comms.message.send [R3] — to: \"Ravi\" · text: \"hi\"");
    }

    #[test]
    fn risk_rules() {
        assert!(!Risk::R2.needs_approval());
        assert!(Risk::R3.needs_approval());
        assert!(Risk::R4.needs_readback());
        assert!(Risk::R0 < Risk::R4);
    }

    #[test]
    fn tool_json_lists_required() {
        let t = send_spec().tool_json();
        assert_eq!(t["parameters"]["required"], json!(["to", "text"]));
        assert_eq!(t["parameters"]["additionalProperties"], json!(false));
    }
}
