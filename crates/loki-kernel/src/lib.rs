//! Safe Action Kernel (PLAN.md §7).
//!
//! * `decide` is pure, deterministic policy: it reads only the risk level
//!   fixed in code and the task's allow-list. Model output, memory, web or
//!   screen text never reach it.
//! * Approvals are rows in SQLite, bound to the exact task, step,
//!   capability and canonical-argument hash, with a single-use nonce and an
//!   expiry. `consume` is the only way to turn an approval into permission
//!   to execute, and it can succeed once.

use loki_registry::{CapabilitySpec, Risk};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Default time a "yes" stays valid.
pub const DEFAULT_APPROVAL_TTL_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Needs the user's "yes"; R4 also needs the exact action read back.
    Approve { readback: bool },
    Deny { reason: String },
}

/// Deterministic policy. `allowed` = capabilities this task may use
/// (`None` = any registered capability).
pub fn decide(spec: &CapabilitySpec, allowed: Option<&[String]>) -> Decision {
    if let Some(list) = allowed {
        if !list.iter().any(|n| n == &spec.name) {
            return Decision::Deny { reason: format!("'{}' is not allowed for this task", spec.name) };
        }
    }
    if spec.risk.needs_approval() {
        Decision::Approve { readback: spec.risk.needs_readback() }
    } else {
        Decision::Allow
    }
}

/// The user's reply to an approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Yes,
    No,
    /// No reply in time. Treated as "no".
    Timeout,
}

/// Parse a typed/spoken reply. Only a clear affirmative counts as yes;
/// anything negative, ambiguous or mixed is "no".
pub fn parse_answer(text: &str) -> Answer {
    let t: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '\'' || c == ' ' { c } else { ' ' })
        .collect();
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() {
        return Answer::No;
    }
    const NEG: &[&str] = &["no", "nope", "nah", "cancel", "stop", "don't", "dont", "not", "never", "wait", "abort"];
    if words.iter().any(|w| NEG.contains(w)) {
        return Answer::No;
    }
    let phrase = words.join(" ");
    const YES: &[&str] = &[
        "yes", "yeah", "yep", "yup", "confirm", "confirmed", "approve", "approved", "do it", "go ahead", "yes do it",
        "yes send it", "send it", "yes please", "affirmative", "proceed", "yes proceed",
    ];
    if YES.contains(&phrase.as_str()) {
        Answer::Yes
    } else {
        Answer::No
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Granted,
    Denied,
    Expired,
    Consumed,
    /// The action changed after the request, so this approval no longer applies.
    Void,
}

impl ApprovalStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Consumed => "consumed",
            Self::Void => "void",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "granted" => Self::Granted,
            "denied" => Self::Denied,
            "consumed" => Self::Consumed,
            "void" => Self::Void,
            _ => Self::Expired,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub nonce: String,
    pub task_id: String,
    pub step_id: String,
    pub capability: String,
    pub args_hash: String,
    pub risk: Risk,
    pub readback: bool,
    /// Exact action shown to the user.
    pub preview: String,
    pub created_ms: u64,
    pub expires_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    NotFound,
    NotGranted(ApprovalStatus),
    Expired,
    AlreadyUsed,
    /// The action being executed is not the one that was approved.
    Mismatch(&'static str),
    Db(String),
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "no such approval"),
            Self::NotGranted(s) => write!(f, "approval is {}", s.as_str()),
            Self::Expired => write!(f, "approval expired"),
            Self::AlreadyUsed => write!(f, "approval was already used"),
            Self::Mismatch(what) => write!(f, "approval does not match this action ({what} changed)"),
            Self::Db(e) => write!(f, "approval store error: {e}"),
        }
    }
}

impl std::error::Error for ApprovalError {}

impl From<rusqlite::Error> for ApprovalError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS approvals (
            nonce       TEXT PRIMARY KEY,
            task_id     TEXT NOT NULL,
            step_id     TEXT NOT NULL,
            capability  TEXT NOT NULL,
            args_hash   TEXT NOT NULL,
            risk        TEXT NOT NULL,
            readback    INTEGER NOT NULL,
            preview     TEXT NOT NULL,
            status      TEXT NOT NULL,
            created_ms  INTEGER NOT NULL,
            expires_ms  INTEGER NOT NULL,
            answered_ms INTEGER,
            consumed_ms INTEGER
        );
        CREATE INDEX IF NOT EXISTS approvals_step ON approvals(step_id);",
    )
}

/// Create a pending approval for one exact action.
#[allow(clippy::too_many_arguments)]
pub fn request(
    conn: &Connection,
    task_id: &str,
    step_id: &str,
    spec: &CapabilitySpec,
    args_hash: &str,
    preview: &str,
    ttl_ms: u64,
    now_ms: u64,
) -> Result<ApprovalRequest, ApprovalError> {
    // Any older open approval for this step is superseded.
    void_for_step(conn, step_id)?;
    let req = ApprovalRequest {
        nonce: loki_core::new_id(),
        task_id: task_id.into(),
        step_id: step_id.into(),
        capability: spec.name.clone(),
        args_hash: args_hash.into(),
        risk: spec.risk,
        readback: spec.risk.needs_readback(),
        preview: preview.into(),
        created_ms: now_ms,
        expires_ms: now_ms + ttl_ms,
    };
    conn.execute(
        "INSERT INTO approvals (nonce, task_id, step_id, capability, args_hash, risk, readback, preview, status, created_ms, expires_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10)",
        params![
            req.nonce,
            req.task_id,
            req.step_id,
            req.capability,
            req.args_hash,
            req.risk.to_string(),
            req.readback as i64,
            req.preview,
            req.created_ms as i64,
            req.expires_ms as i64
        ],
    )?;
    Ok(req)
}

/// Record the user's answer. A "yes" after expiry does not count.
pub fn answer(conn: &Connection, nonce: &str, ans: Answer, now_ms: u64) -> Result<ApprovalStatus, ApprovalError> {
    let row: Option<(String, i64)> = conn
        .query_row("SELECT status, expires_ms FROM approvals WHERE nonce = ?1", [nonce], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (status, expires) = row.ok_or(ApprovalError::NotFound)?;
    let status = ApprovalStatus::parse(&status);
    if status != ApprovalStatus::Pending {
        return Err(ApprovalError::NotGranted(status));
    }
    let new = if now_ms > expires as u64 {
        ApprovalStatus::Expired
    } else {
        match ans {
            Answer::Yes => ApprovalStatus::Granted,
            Answer::No => ApprovalStatus::Denied,
            Answer::Timeout => ApprovalStatus::Expired,
        }
    };
    conn.execute(
        "UPDATE approvals SET status = ?1, answered_ms = ?2 WHERE nonce = ?3 AND status = 'pending'",
        params![new.as_str(), now_ms as i64, nonce],
    )?;
    if new == ApprovalStatus::Expired && ans == Answer::Yes {
        return Err(ApprovalError::Expired);
    }
    Ok(new)
}

/// Turn a granted approval into permission to execute exactly this action.
/// Succeeds at most once per nonce.
pub fn consume(
    conn: &Connection,
    nonce: &str,
    task_id: &str,
    step_id: &str,
    capability: &str,
    args_hash: &str,
    now_ms: u64,
) -> Result<(), ApprovalError> {
    let tx = conn.unchecked_transaction()?;
    let row: Option<(String, String, String, String, String, i64)> = tx
        .query_row(
            "SELECT task_id, step_id, capability, args_hash, status, expires_ms FROM approvals WHERE nonce = ?1",
            [nonce],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    let (t, s, c, h, status, expires) = row.ok_or(ApprovalError::NotFound)?;
    match ApprovalStatus::parse(&status) {
        ApprovalStatus::Granted => {}
        ApprovalStatus::Consumed => return Err(ApprovalError::AlreadyUsed),
        other => return Err(ApprovalError::NotGranted(other)),
    }
    if t != task_id {
        return Err(ApprovalError::Mismatch("task"));
    }
    if s != step_id {
        return Err(ApprovalError::Mismatch("step"));
    }
    if c != capability {
        return Err(ApprovalError::Mismatch("capability"));
    }
    if h != args_hash {
        tx.execute("UPDATE approvals SET status = 'void' WHERE nonce = ?1", [nonce])?;
        tx.commit()?;
        return Err(ApprovalError::Mismatch("arguments"));
    }
    if now_ms > expires as u64 {
        tx.execute("UPDATE approvals SET status = 'expired' WHERE nonce = ?1", [nonce])?;
        tx.commit()?;
        return Err(ApprovalError::Expired);
    }
    let n = tx.execute(
        "UPDATE approvals SET status = 'consumed', consumed_ms = ?1 WHERE nonce = ?2 AND status = 'granted'",
        params![now_ms as i64, nonce],
    )?;
    if n != 1 {
        return Err(ApprovalError::AlreadyUsed);
    }
    tx.commit()?;
    Ok(())
}

/// Void every open (pending or granted) approval for a step. Called when
/// the step's action changes.
pub fn void_for_step(conn: &Connection, step_id: &str) -> Result<usize, ApprovalError> {
    Ok(conn.execute(
        "UPDATE approvals SET status = 'void' WHERE step_id = ?1 AND status IN ('pending', 'granted')",
        [step_id],
    )?)
}

/// Expire every open approval past its deadline (e.g. after a restart).
pub fn expire_stale(conn: &Connection, now_ms: u64) -> Result<usize, ApprovalError> {
    Ok(conn.execute(
        "UPDATE approvals SET status = 'expired' WHERE status IN ('pending', 'granted') AND expires_ms < ?1",
        [now_ms as i64],
    )?)
}

pub fn status(conn: &Connection, nonce: &str) -> Result<ApprovalStatus, ApprovalError> {
    let s: Option<String> = conn.query_row("SELECT status FROM approvals WHERE nonce = ?1", [nonce], |r| r.get(0)).optional()?;
    s.map(|s| ApprovalStatus::parse(&s)).ok_or(ApprovalError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loki_registry::{Param, RetryPolicy};

    fn spec(risk: Risk) -> CapabilitySpec {
        CapabilitySpec {
            name: "comms.send".into(),
            version: 1,
            description: "send".into(),
            risk,
            params: vec![Param::text("to", "to", 50)],
            timeout_ms: 1000,
            retry: RetryPolicy::NONE,
            online: false,
            target_param: Some("to".into()),
        }
    }

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        c
    }

    fn granted(c: &Connection) -> ApprovalRequest {
        let r = request(c, "t1", "s1", &spec(Risk::R3), "h1", "send to Ravi", 1000, 0).unwrap();
        assert_eq!(answer(c, &r.nonce, Answer::Yes, 10).unwrap(), ApprovalStatus::Granted);
        r
    }

    #[test]
    fn policy_is_risk_based_and_respects_allow_list() {
        assert_eq!(decide(&spec(Risk::R1), None), Decision::Allow);
        assert_eq!(decide(&spec(Risk::R3), None), Decision::Approve { readback: false });
        assert_eq!(decide(&spec(Risk::R4), None), Decision::Approve { readback: true });
        assert!(matches!(decide(&spec(Risk::R0), Some(&["other".to_string()])), Decision::Deny { .. }));
    }

    #[test]
    fn exact_match_consumes_once() {
        let c = db();
        let r = granted(&c);
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h1", 20), Ok(()));
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h1", 21), Err(ApprovalError::AlreadyUsed));
    }

    #[test]
    fn changed_arguments_void_the_approval() {
        let c = db();
        let r = granted(&c);
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h2", 20), Err(ApprovalError::Mismatch("arguments")));
        // Voided: even the original hash no longer works.
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h1", 21), Err(ApprovalError::NotGranted(ApprovalStatus::Void)));
    }

    #[test]
    fn wrong_step_task_or_capability_is_refused() {
        let c = db();
        let r = granted(&c);
        assert_eq!(consume(&c, &r.nonce, "t1", "s2", "comms.send", "h1", 20), Err(ApprovalError::Mismatch("step")));
        assert_eq!(consume(&c, &r.nonce, "t9", "s1", "comms.send", "h1", 20), Err(ApprovalError::Mismatch("task")));
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.delete", "h1", 20), Err(ApprovalError::Mismatch("capability")));
    }

    #[test]
    fn stale_approvals_are_refused() {
        let c = db();
        let r = granted(&c);
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h1", 5_000), Err(ApprovalError::Expired));
        // A late "yes" doesn't count either.
        let r2 = request(&c, "t1", "s1", &spec(Risk::R3), "h1", "p", 1000, 0).unwrap();
        assert_eq!(answer(&c, &r2.nonce, Answer::Yes, 2_000), Err(ApprovalError::Expired));
        assert_eq!(status(&c, &r2.nonce).unwrap(), ApprovalStatus::Expired);
    }

    #[test]
    fn denied_or_unknown_never_authorises() {
        let c = db();
        let r = request(&c, "t1", "s1", &spec(Risk::R3), "h1", "p", 1000, 0).unwrap();
        answer(&c, &r.nonce, Answer::No, 1).unwrap();
        assert_eq!(consume(&c, &r.nonce, "t1", "s1", "comms.send", "h1", 2), Err(ApprovalError::NotGranted(ApprovalStatus::Denied)));
        assert_eq!(consume(&c, "made-up", "t1", "s1", "comms.send", "h1", 2), Err(ApprovalError::NotFound));
    }

    #[test]
    fn new_request_voids_previous_one_for_step() {
        let c = db();
        let r = granted(&c);
        let _r2 = request(&c, "t1", "s1", &spec(Risk::R3), "h1", "p", 1000, 30).unwrap();
        assert_eq!(status(&c, &r.nonce).unwrap(), ApprovalStatus::Void);
    }

    #[test]
    fn answers_are_strict() {
        assert_eq!(parse_answer("Yes"), Answer::Yes);
        assert_eq!(parse_answer("yes, send it!"), Answer::Yes); // punctuation ignored
        assert_eq!(parse_answer("yes send it to everyone"), Answer::No); // extra words: not on the list
        assert_eq!(parse_answer("go ahead"), Answer::Yes);
        assert_eq!(parse_answer("yes don't"), Answer::No);
        assert_eq!(parse_answer("no"), Answer::No);
        assert_eq!(parse_answer("maybe"), Answer::No);
        assert_eq!(parse_answer(""), Answer::No);
        assert_eq!(parse_answer("wait, yes"), Answer::No);
    }
}
