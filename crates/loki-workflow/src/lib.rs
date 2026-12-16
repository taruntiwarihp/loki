//! Durable Workflow Engine (PLAN.md §7b).
//!
//! Tasks and steps live in SQLite (WAL, synchronous=FULL). The engine:
//! * persists a step as `running` **before** its side effect and the result
//!   **after** it, so a crash can always be detected;
//! * never retries an uncertain action blindly: it asks the capability to
//!   reconcile (did it happen?) and only retries on a definite "no";
//! * routes R3/R4 actions through the kernel's single-use, action-bound
//!   approvals, re-reading the step right before execution;
//! * checks for cancellation before every step;
//! * traces every decision through the flight recorder.

mod replay;

pub use replay::{replay, ReplayReport, ReplayRow};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use loki_kernel::{self as kernel, Answer, ApprovalRequest, ApprovalStatus, Decision};
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Reconciled, Registry, ResultState, ValidArgs};
use loki_trace::{Recorder, Stage};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

macro_rules! str_enum {
    ($name:ident { $($v:ident => $s:literal),* $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($v),* }
        impl $name {
            pub fn as_str(self) -> &'static str { match self { $(Self::$v => $s),* } }
            pub fn parse(s: &str) -> Option<Self> { match s { $($s => Some(Self::$v),)* _ => None } }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
        }
    };
}

str_enum!(TaskStatus {
    Created => "created",
    Planning => "planning",
    AwaitingApproval => "awaiting_approval",
    Running => "running",
    Paused => "paused",
    Completed => "completed",
    PartiallyCompleted => "partially_completed",
    Failed => "failed",
    Cancelled => "cancelled",
    OutcomeUnknown => "outcome_unknown",
});

str_enum!(StepStatus {
    Pending => "pending",
    Ready => "ready",
    Running => "running",
    AwaitingApproval => "awaiting_approval",
    Succeeded => "succeeded",
    Failed => "failed",
    Skipped => "skipped",
    Cancelled => "cancelled",
    OutcomeUnknown => "outcome_unknown",
});

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::PartiallyCompleted | Self::Failed | Self::Cancelled | Self::OutcomeUnknown)
    }
}

impl StepStatus {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Ready | Self::Running | Self::AwaitingApproval)
    }
}

fn rs_to_str(s: ResultState) -> String {
    serde_json::to_value(s).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}

fn rs_from_str(s: &str) -> Option<ResultState> {
    serde_json::from_value(Value::String(s.into())).ok()
}

/// One step of a plan, as proposed (e.g. by the model). Untrusted until validated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepSpec {
    pub capability: String,
    pub args: Value,
    /// Indexes of earlier steps this one depends on.
    #[serde(default)]
    pub depends_on: Vec<usize>,
}

impl StepSpec {
    pub fn new(capability: &str, args: Value) -> Self {
        Self { capability: capability.into(), args, depends_on: vec![] }
    }
    pub fn after(mut self, deps: &[usize]) -> Self {
        self.depends_on = deps.to_vec();
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    pub status: TaskStatus,
    pub plan_version: u32,
    pub allowed: Option<Vec<String>>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub id: String,
    pub task_id: String,
    pub seq: u32,
    pub capability: String,
    pub args: Value,
    pub args_hash: String,
    pub status: StepStatus,
    pub idempotency_key: String,
    pub attempts: u32,
    pub result_state: Option<ResultState>,
    pub result_summary: Option<String>,
    pub depends_on: Vec<String>,
}

/// Asks the user to approve one exact action.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn ask(&self, req: &ApprovalRequest) -> Answer;
}

/// Approver with pre-set answers (tests, replay). Runs out → `Timeout`.
#[derive(Default)]
pub struct ScriptedApprover {
    answers: Mutex<VecDeque<Answer>>,
    pub asked: Mutex<Vec<ApprovalRequest>>,
}

impl ScriptedApprover {
    pub fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self { answers: Mutex::new(answers.into_iter().collect()), asked: Mutex::new(vec![]) }
    }
}

#[async_trait]
impl Approver for ScriptedApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Answer {
        self.asked.lock().unwrap().push(req.clone());
        self.answers.lock().unwrap().pop_front().unwrap_or(Answer::Timeout)
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id              TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    title           TEXT NOT NULL,
    status          TEXT NOT NULL,
    plan_version    INTEGER NOT NULL,
    allowed         TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    deadline_at     INTEGER
);
CREATE TABLE IF NOT EXISTS task_steps (
    id              TEXT PRIMARY KEY,
    task_id         TEXT NOT NULL REFERENCES tasks(id),
    seq             INTEGER NOT NULL,
    capability      TEXT NOT NULL,
    args_json       TEXT NOT NULL,
    args_hash       TEXT NOT NULL,
    status          TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    result_state    TEXT,
    result_summary  TEXT,
    started_at      INTEGER,
    completed_at    INTEGER,
    UNIQUE (task_id, seq)
);
CREATE TABLE IF NOT EXISTS task_deps (
    step_id    TEXT NOT NULL REFERENCES task_steps(id),
    depends_on TEXT NOT NULL REFERENCES task_steps(id),
    PRIMARY KEY (step_id, depends_on)
);
CREATE INDEX IF NOT EXISTS steps_task ON task_steps(task_id, seq);
CREATE INDEX IF NOT EXISTS steps_status ON task_steps(status);
";

pub struct Engine {
    db: Mutex<Connection>,
    reg: Arc<Registry>,
    approval_ttl_ms: u64,
    max_reasks: u32,
}

fn now() -> u64 {
    loki_core::now_ms()
}

impl Engine {
    pub fn open(path: &Path, reg: Arc<Registry>) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn, reg)
    }

    pub fn open_in_memory(reg: Arc<Registry>) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, reg)
    }

    fn init(conn: Connection, reg: Arc<Registry>) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // Returns a row; ignore its value (in-memory DBs report "memory").
        let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()));
        conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        conn.execute_batch(SCHEMA)?;
        kernel::migrate(&conn)?;
        Ok(Self { db: Mutex::new(conn), reg, approval_ttl_ms: kernel::DEFAULT_APPROVAL_TTL_MS, max_reasks: 3 })
    }

    pub fn with_approval_ttl(mut self, ms: u64) -> Self {
        self.approval_ttl_ms = ms;
        self
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.reg
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().expect("workflow db lock poisoned")
    }

    // ------------------------------------------------------------------
    // Planning
    // ------------------------------------------------------------------

    /// Validate a proposed plan and persist it. Nothing runs yet.
    pub fn create_task(
        &self,
        conversation_id: &str,
        title: &str,
        steps: Vec<StepSpec>,
        allowed: Option<Vec<String>>,
        rec: &Recorder,
    ) -> Result<String> {
        let task_id = loki_core::new_id();
        let mut rows = Vec::new();
        for (i, s) in steps.iter().enumerate() {
            let cap = self.reg.get(&s.capability).ok_or_else(|| anyhow!("step {i}: unknown capability '{}'", s.capability))?;
            let valid = cap.spec().validate(&s.args).map_err(|e| anyhow!("step {i} ({}): {e}", s.capability))?;
            for &d in &s.depends_on {
                if d >= i {
                    bail!("step {i}: may only depend on earlier steps (got {d})");
                }
            }
            rows.push((loki_core::new_id(), cap.spec().clone(), valid));
        }

        let t = now();
        {
            let db = self.db();
            let tx = db.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO tasks (id, conversation_id, title, status, plan_version, allowed, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'created', 1, ?4, ?5, ?5)",
                params![task_id, conversation_id, title, allowed.as_ref().map(|a| serde_json::to_string(a).unwrap()), t as i64],
            )?;
            for (i, (sid, spec, valid)) in rows.iter().enumerate() {
                tx.execute(
                    "INSERT INTO task_steps (id, task_id, seq, capability, args_json, args_hash, status, idempotency_key)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                    params![sid, task_id, i as i64, spec.name, valid.json, valid.hash, idem_key(&task_id, i, &valid.hash)],
                )?;
                for &d in &steps[i].depends_on {
                    tx.execute("INSERT INTO task_deps (step_id, depends_on) VALUES (?1, ?2)", params![sid, rows[d].0])?;
                }
            }
            tx.commit()?;
        }

        let step_json: Vec<Value> = rows
            .iter()
            .enumerate()
            .map(|(i, (_, spec, valid))| {
                json!({
                    "seq": i,
                    "capability": spec.name,
                    "risk": spec.risk,
                    "args": trace_args(rec, &valid.value),
                    "args_hash": valid.hash,
                    "depends_on": steps[i].depends_on,
                })
            })
            .collect();
        rec.emit(
            Stage::Plan,
            "task_created",
            json!({ "task_id": task_id, "title": rec.content(title), "plan_version": 1, "allowed": allowed, "steps": step_json }),
        );
        Ok(task_id)
    }

    /// Change a step's arguments before it runs. Voids any approval for it.
    pub fn amend_step_args(&self, step_id: &str, args: Value, rec: &Recorder) -> Result<()> {
        let step = self.step(step_id)?;
        if !matches!(step.status, StepStatus::Pending | StepStatus::AwaitingApproval) {
            bail!("step {} is {} and can no longer be changed", step.seq, step.status);
        }
        let cap = self.reg.get(&step.capability).ok_or_else(|| anyhow!("unknown capability"))?;
        let valid = cap.spec().validate(&args)?;
        let db = self.db();
        let tx = db.unchecked_transaction()?;
        tx.execute(
            "UPDATE task_steps SET args_json = ?1, args_hash = ?2, idempotency_key = ?3 WHERE id = ?4",
            params![valid.json, valid.hash, idem_key(&step.task_id, step.seq as usize, &valid.hash), step_id],
        )?;
        tx.execute(
            "UPDATE tasks SET plan_version = plan_version + 1, updated_at = ?1 WHERE id = ?2",
            params![now() as i64, step.task_id],
        )?;
        let voided = kernel::void_for_step(&tx, step_id)?;
        tx.commit()?;
        drop(db);
        rec.emit(
            Stage::Plan,
            "step_amended",
            json!({ "task_id": step.task_id, "seq": step.seq, "args": trace_args(rec, &valid.value), "args_hash": valid.hash, "approvals_voided": voided }),
        );
        Ok(())
    }

    /// Stop a task. Open steps are cancelled and their approvals voided; a
    /// step already executing finishes, but nothing after it starts.
    pub fn cancel(&self, task_id: &str, rec: &Recorder) -> Result<()> {
        let task = self.task(task_id)?;
        if task.status.is_terminal() {
            return Ok(());
        }
        self.set_task_status(task_id, TaskStatus::Cancelled)?;
        self.cancel_open_steps(task_id)?;
        rec.emit(Stage::Execute, "task_cancelled", json!({ "task_id": task_id }));
        Ok(())
    }

    fn cancel_open_steps(&self, task_id: &str) -> Result<()> {
        let db = self.db();
        let ids: Vec<String> = {
            let mut st = db.prepare("SELECT id FROM task_steps WHERE task_id = ?1 AND status IN ('pending','ready','awaiting_approval')")?;
            let rows = st.query_map([task_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            kernel::void_for_step(&db, id)?;
            db.execute(
                "UPDATE task_steps SET status = 'cancelled', result_summary = 'cancelled', completed_at = ?1 WHERE id = ?2",
                params![now() as i64, id],
            )?;
        }
        Ok(())
    }

    /// The user tells Loki whether an uncertain action really happened.
    pub fn resolve_unknown(&self, step_id: &str, happened: bool, rec: &Recorder) -> Result<()> {
        let step = self.step(step_id)?;
        if step.status != StepStatus::OutcomeUnknown {
            bail!("step {} is {}, not outcome_unknown", step.seq, step.status);
        }
        let (status, state, summary) = if happened {
            (StepStatus::Succeeded, ResultState::Verified, "confirmed by user")
        } else {
            (StepStatus::Failed, ResultState::Failed, "user confirmed it did not happen")
        };
        self.finish_step(step_id, status, Some(state), summary)?;
        let derived = self.derive_status(&step.task_id)?;
        self.set_task_status(&step.task_id, derived)?;
        rec.emit(Stage::Verify, "resolved_by_user", json!({ "task_id": step.task_id, "seq": step.seq, "happened": happened, "task_status": derived }));
        Ok(())
    }

    // ------------------------------------------------------------------
    // Execution
    // ------------------------------------------------------------------

    /// Run (or resume) a task until it finishes, is cancelled, or needs the
    /// user. Steps left `running` by a crash are reconciled first.
    pub async fn run(&self, task_id: &str, approver: &dyn Approver, rec: &Recorder) -> Result<TaskStatus> {
        let task = self.task(task_id)?;
        if task.status.is_terminal() {
            return Ok(task.status);
        }
        self.recover_where(Some(task_id), rec).await?;
        self.set_task_status(task_id, TaskStatus::Running)?;
        rec.emit(Stage::Execute, "task_run_started", json!({ "task_id": task_id, "plan_version": task.plan_version }));

        let mut reasks: HashMap<String, u32> = HashMap::new();
        loop {
            if self.task(task_id)?.status == TaskStatus::Cancelled {
                self.cancel_open_steps(task_id)?;
                break;
            }
            let steps = self.steps(task_id)?;
            let status_of: HashMap<&str, StepStatus> = steps.iter().map(|s| (s.id.as_str(), s.status)).collect();
            let mut next = None;
            let mut changed = false;
            for s in &steps {
                if s.status != StepStatus::Pending {
                    continue;
                }
                let deps: Vec<StepStatus> =
                    s.depends_on.iter().map(|d| status_of.get(d.as_str()).copied().unwrap_or(StepStatus::Failed)).collect();
                if deps.iter().any(|d| matches!(d, StepStatus::Failed | StepStatus::Skipped | StepStatus::Cancelled | StepStatus::OutcomeUnknown)) {
                    self.finish_step(&s.id, StepStatus::Skipped, None, "skipped: an earlier step did not succeed")?;
                    rec.emit(Stage::Execute, "step_skipped", json!({ "seq": s.seq }));
                    changed = true;
                    continue;
                }
                if deps.iter().all(|d| *d == StepStatus::Succeeded) {
                    next = Some(s.clone());
                    break;
                }
            }
            match next {
                Some(step) => self.run_step(&step, approver, rec, &mut reasks).await?,
                None if changed => continue,
                None => break,
            }
        }

        let status = if self.task(task_id)?.status == TaskStatus::Cancelled { TaskStatus::Cancelled } else { self.derive_status(task_id)? };
        self.set_task_status(task_id, status)?;
        let summary: Vec<Value> = self
            .steps(task_id)?
            .iter()
            .map(|s| json!({ "seq": s.seq, "status": s.status, "result_state": s.result_state, "attempts": s.attempts }))
            .collect();
        rec.emit(Stage::Output, "task_finished", json!({ "task_id": task_id, "status": status, "steps": summary }));
        Ok(status)
    }

    async fn run_step(&self, step: &Step, approver: &dyn Approver, rec: &Recorder, reasks: &mut HashMap<String, u32>) -> Result<()> {
        let seq = step.seq;
        let Some(cap) = self.reg.get(&step.capability) else {
            self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), "unknown capability")?;
            rec.emit(Stage::Policy, "policy_denied", json!({ "seq": seq, "reason": "unknown capability" }));
            return Ok(());
        };
        let spec = cap.spec().clone();

        // Re-validate what is stored: the DB is not trusted either.
        let valid = match spec.validate(&step.args) {
            Ok(v) if v.hash == step.args_hash => v,
            Ok(_) => return self.deny(step, "integrity check failed: arguments changed outside the engine", rec),
            Err(e) => return self.deny(step, &format!("invalid arguments: {e}"), rec),
        };

        let allowed = self.task(&step.task_id)?.allowed;
        let decision = kernel::decide(&spec, allowed.as_deref());
        rec.emit(Stage::Policy, "policy_decision", json!({ "seq": seq, "capability": spec.name, "risk": spec.risk, "decision": decision }));

        match decision {
            Decision::Deny { reason } => self.deny(step, &reason, rec),
            Decision::Allow => self.execute_step(step, &spec, cap, &valid, rec).await,
            Decision::Approve { .. } => {
                let preview = spec.preview(&valid);
                self.set_step_status(&step.id, StepStatus::AwaitingApproval)?;
                self.set_task_status(&step.task_id, TaskStatus::AwaitingApproval)?;
                let req = {
                    let db = self.db();
                    kernel::request(&db, &step.task_id, &step.id, &spec, &valid.hash, &preview, self.approval_ttl_ms, now())?
                };
                rec.emit(
                    Stage::Approval,
                    "approval_requested",
                    json!({ "seq": seq, "nonce": req.nonce, "capability": spec.name, "risk": spec.risk,
                            "readback": req.readback, "args_hash": valid.hash, "preview": rec.content(&preview) }),
                );

                let ans = approver.ask(&req).await;
                let res = {
                    let db = self.db();
                    kernel::answer(&db, &req.nonce, ans, now())
                };
                rec.emit(
                    Stage::Approval,
                    "approval_answered",
                    json!({ "seq": seq, "nonce": req.nonce, "answer": ans,
                            "result": match &res { Ok(s) => format!("{s:?}").to_lowercase(), Err(e) => e.to_string() } }),
                );
                let granted = ans == Answer::Yes && res == Ok(ApprovalStatus::Granted);
                if !granted {
                    if ans == Answer::Yes {
                        // A "yes" that came too late: ask again.
                        return self.reask(step, "approval expired before it was confirmed", reasks, rec);
                    }
                    self.finish_step(&step.id, StepStatus::Cancelled, None, "you declined")?;
                    self.set_task_status(&step.task_id, TaskStatus::Running)?;
                    rec.emit(Stage::Execute, "step_finished", json!({ "seq": seq, "status": StepStatus::Cancelled }));
                    return Ok(());
                }

                // Bind: the action executed must be exactly the one approved,
                // as it is in the store *now*.
                let fresh = self.step(&step.id)?;
                let fresh_valid = match spec.validate(&fresh.args) {
                    Ok(v) => v,
                    Err(e) => return self.deny(step, &format!("invalid arguments: {e}"), rec),
                };
                let consumed = {
                    let db = self.db();
                    kernel::consume(&db, &req.nonce, &fresh.task_id, &fresh.id, &spec.name, &fresh_valid.hash, now())
                };
                match consumed {
                    Ok(()) => {
                        rec.emit(Stage::Approval, "approval_consumed", json!({ "seq": seq, "nonce": req.nonce }));
                        self.execute_step(&fresh, &spec, cap, &fresh_valid, rec).await
                    }
                    Err(e) => self.reask(step, &e.to_string(), reasks, rec),
                }
            }
        }
    }

    fn deny(&self, step: &Step, reason: &str, rec: &Recorder) -> Result<()> {
        self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), reason)?;
        rec.emit(Stage::Policy, "policy_denied", json!({ "seq": step.seq, "reason": reason }));
        Ok(())
    }

    fn reask(&self, step: &Step, reason: &str, reasks: &mut HashMap<String, u32>, rec: &Recorder) -> Result<()> {
        rec.emit(Stage::Approval, "approval_rejected", json!({ "seq": step.seq, "reason": reason }));
        let n = reasks.entry(step.id.clone()).or_insert(0);
        *n += 1;
        if *n >= self.max_reasks {
            self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), "approval could not be confirmed")?;
        } else {
            self.set_step_status(&step.id, StepStatus::Pending)?;
        }
        self.set_task_status(&step.task_id, TaskStatus::Running)?;
        Ok(())
    }

    async fn execute_step(&self, step: &Step, spec: &CapabilitySpec, cap: Arc<dyn Capability>, valid: &ValidArgs, rec: &Recorder) -> Result<()> {
        self.set_task_status(&step.task_id, TaskStatus::Running)?;
        // Write-ahead: durable *before* the side effect.
        let attempt = self.mark_running(&step.id)?;
        let ctx = ExecCtx { task_id: step.task_id.clone(), step_id: step.id.clone(), idempotency_key: step.idempotency_key.clone(), attempt };
        rec.emit(Stage::Execute, "step_started", json!({ "seq": step.seq, "capability": spec.name, "attempt": attempt, "args_hash": valid.hash }));

        let outcome = match tokio::time::timeout(Duration::from_millis(spec.timeout_ms), cap.execute(&ctx, &valid.value)).await {
            Ok(o) => o,
            Err(_) => Outcome::unknown(format!("timed out after {} ms", spec.timeout_ms)),
        };
        rec.emit(
            Stage::Execute,
            "step_outcome",
            json!({ "seq": step.seq, "attempt": attempt, "state": outcome.state, "retryable": outcome.retryable, "summary": outcome.summary }),
        );

        match outcome.state {
            ResultState::Verified | ResultState::HandedOff | ResultState::SubmittedUnverified => {
                self.finish_step(&step.id, StepStatus::Succeeded, Some(outcome.state), &outcome.summary)?;
            }
            ResultState::Failed => {
                if outcome.retryable && attempt < spec.retry.max_attempts {
                    self.retry_later(&step.id, &outcome.summary)?;
                    rec.emit(Stage::Execute, "step_retry", json!({ "seq": step.seq, "attempt": attempt }));
                    tokio::time::sleep(Duration::from_millis(spec.retry.backoff_ms)).await;
                } else {
                    self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), &outcome.summary)?;
                }
            }
            ResultState::Unknown => {
                // Never retry blindly: find out whether it happened.
                let r = cap.reconcile(&ctx, &valid.value).await;
                rec.emit(Stage::Verify, "reconciled", json!({ "seq": step.seq, "attempt": attempt, "result": r }));
                self.apply_reconciled(step, spec, attempt, r)?;
            }
        }
        let after = self.step(&step.id)?;
        rec.emit(Stage::Execute, "step_finished", json!({ "seq": step.seq, "status": after.status, "result_state": after.result_state }));
        Ok(())
    }

    fn apply_reconciled(&self, step: &Step, spec: &CapabilitySpec, attempt: u32, r: Reconciled) -> Result<()> {
        match r {
            Reconciled::Done { outcome } if outcome.state.is_success() => {
                self.finish_step(&step.id, StepStatus::Succeeded, Some(outcome.state), &outcome.summary)
            }
            Reconciled::Done { outcome } => self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), &outcome.summary),
            Reconciled::NotDone if attempt < spec.retry.max_attempts => self.retry_later(&step.id, "did not happen; will retry"),
            Reconciled::NotDone => self.finish_step(&step.id, StepStatus::Failed, Some(ResultState::Failed), "did not happen"),
            Reconciled::Unknown => self.finish_step(
                &step.id,
                StepStatus::OutcomeUnknown,
                Some(ResultState::Unknown),
                "could not confirm whether this happened; please check",
            ),
        }
    }

    // ------------------------------------------------------------------
    // Recovery
    // ------------------------------------------------------------------

    /// After a restart: expire stale approvals, reconcile every step left
    /// `running`, return ids of tasks that still need to run.
    pub async fn recover(&self, rec: &Recorder) -> Result<Vec<String>> {
        self.recover_where(None, rec).await?;
        let db = self.db();
        let mut st = db.prepare(
            "SELECT id FROM tasks WHERE status NOT IN ('completed','partially_completed','failed','cancelled','outcome_unknown') ORDER BY created_at",
        )?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    async fn recover_where(&self, task_id: Option<&str>, rec: &Recorder) -> Result<()> {
        {
            let db = self.db();
            kernel::expire_stale(&db, now())?;
        }
        let stuck: Vec<Step> = self
            .all_steps_with_status(&[StepStatus::Running, StepStatus::AwaitingApproval], task_id)?;
        for step in stuck {
            if step.status == StepStatus::AwaitingApproval {
                {
                    let db = self.db();
                    kernel::void_for_step(&db, &step.id)?;
                }
                self.set_step_status(&step.id, StepStatus::Pending)?;
                rec.emit(Stage::Approval, "approval_voided_on_restart", json!({ "task_id": step.task_id, "seq": step.seq }));
                continue;
            }
            // Interrupted mid-action: did it happen?
            let Some(cap) = self.reg.get(&step.capability) else {
                self.finish_step(&step.id, StepStatus::OutcomeUnknown, Some(ResultState::Unknown), "capability missing after restart")?;
                continue;
            };
            let ctx = ExecCtx {
                task_id: step.task_id.clone(),
                step_id: step.id.clone(),
                idempotency_key: step.idempotency_key.clone(),
                attempt: step.attempts,
            };
            let r = cap.reconcile(&ctx, &step.args).await;
            rec.emit(Stage::Verify, "recovered", json!({ "task_id": step.task_id, "seq": step.seq, "attempt": step.attempts, "result": r }));
            let spec = cap.spec().clone();
            self.apply_reconciled(&step, &spec, step.attempts, r)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    pub fn task(&self, id: &str) -> Result<Task> {
        let db = self.db();
        db.query_row(
            "SELECT id, conversation_id, title, status, plan_version, allowed, created_at, updated_at FROM tasks WHERE id = ?1",
            [id],
            row_to_task,
        )
        .optional()?
        .ok_or_else(|| anyhow!("no task '{id}'"))
    }

    pub fn list_tasks(&self, limit: usize) -> Result<Vec<Task>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT id, conversation_id, title, status, plan_version, allowed, created_at, updated_at FROM tasks
             ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = st.query_map([limit as i64], row_to_task)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Find a task by id prefix or `last`.
    pub fn find_task(&self, id: &str) -> Result<Task> {
        if id == "last" {
            return self.list_tasks(1)?.into_iter().next().ok_or_else(|| anyhow!("no tasks yet"));
        }
        let db = self.db();
        let found: Option<String> = db
            .query_row("SELECT id FROM tasks WHERE id LIKE ?1 || '%' ORDER BY created_at DESC LIMIT 1", [id], |r| r.get(0))
            .optional()?;
        drop(db);
        self.task(&found.ok_or_else(|| anyhow!("no task matching '{id}'"))?)
    }

    pub fn step(&self, id: &str) -> Result<Step> {
        let db = self.db();
        let mut step = db
            .query_row(&format!("{STEP_SELECT} WHERE id = ?1"), [id], row_to_step)
            .optional()?
            .ok_or_else(|| anyhow!("no step '{id}'"))?;
        step.depends_on = deps_of(&db, &step.id)?;
        Ok(step)
    }

    pub fn steps(&self, task_id: &str) -> Result<Vec<Step>> {
        let db = self.db();
        let mut st = db.prepare(&format!("{STEP_SELECT} WHERE task_id = ?1 ORDER BY seq"))?;
        let mut steps = st.query_map([task_id], row_to_step)?.collect::<rusqlite::Result<Vec<_>>>()?;
        for s in &mut steps {
            s.depends_on = deps_of(&db, &s.id)?;
        }
        Ok(steps)
    }

    fn all_steps_with_status(&self, statuses: &[StepStatus], task_id: Option<&str>) -> Result<Vec<Step>> {
        let db = self.db();
        let list = statuses.iter().map(|s| format!("'{}'", s.as_str())).collect::<Vec<_>>().join(",");
        let sql = format!("{STEP_SELECT} WHERE status IN ({list}) AND (?1 IS NULL OR task_id = ?1) ORDER BY task_id, seq");
        let mut st = db.prepare(&sql)?;
        let mut steps = st.query_map([task_id], row_to_step)?.collect::<rusqlite::Result<Vec<_>>>()?;
        for s in &mut steps {
            s.depends_on = deps_of(&db, &s.id)?;
        }
        Ok(steps)
    }

    fn derive_status(&self, task_id: &str) -> Result<TaskStatus> {
        let steps = self.steps(task_id)?;
        if steps.is_empty() {
            return Ok(TaskStatus::Completed);
        }
        if steps.iter().any(|s| s.status.is_open()) {
            return Ok(TaskStatus::Paused);
        }
        if steps.iter().any(|s| s.status == StepStatus::OutcomeUnknown) {
            return Ok(TaskStatus::OutcomeUnknown);
        }
        let ok = steps.iter().filter(|s| s.status == StepStatus::Succeeded).count();
        Ok(if ok == steps.len() {
            TaskStatus::Completed
        } else if ok == 0 {
            if steps.iter().any(|s| s.status == StepStatus::Cancelled) {
                TaskStatus::Cancelled
            } else {
                TaskStatus::Failed
            }
        } else {
            TaskStatus::PartiallyCompleted
        })
    }

    // ------------------------------------------------------------------
    // State writes (each is its own durable transaction)
    // ------------------------------------------------------------------

    fn set_task_status(&self, task_id: &str, status: TaskStatus) -> Result<()> {
        // A cancel (possibly from another process) is never overwritten.
        self.db().execute(
            "UPDATE tasks SET status = ?1, updated_at = ?2 WHERE id = ?3 AND (status != 'cancelled' OR ?1 = 'cancelled')",
            params![status.as_str(), now() as i64, task_id],
        )?;
        Ok(())
    }

    fn set_step_status(&self, step_id: &str, status: StepStatus) -> Result<()> {
        self.db().execute("UPDATE task_steps SET status = ?1 WHERE id = ?2", params![status.as_str(), step_id])?;
        Ok(())
    }

    /// Mark running and count the attempt; returns the attempt number.
    fn mark_running(&self, step_id: &str) -> Result<u32> {
        let db = self.db();
        db.execute(
            "UPDATE task_steps SET status = 'running', attempts = attempts + 1, started_at = ?1 WHERE id = ?2",
            params![now() as i64, step_id],
        )?;
        let n: i64 = db.query_row("SELECT attempts FROM task_steps WHERE id = ?1", [step_id], |r| r.get(0))?;
        Ok(n as u32)
    }

    fn retry_later(&self, step_id: &str, summary: &str) -> Result<()> {
        self.db().execute(
            "UPDATE task_steps SET status = 'pending', result_summary = ?1 WHERE id = ?2",
            params![summary, step_id],
        )?;
        Ok(())
    }

    fn finish_step(&self, step_id: &str, status: StepStatus, state: Option<ResultState>, summary: &str) -> Result<()> {
        self.db().execute(
            "UPDATE task_steps SET status = ?1, result_state = ?2, result_summary = ?3, completed_at = ?4 WHERE id = ?5",
            params![status.as_str(), state.map(rs_to_str), summary, now() as i64, step_id],
        )?;
        Ok(())
    }
}

const STEP_SELECT: &str = "SELECT id, task_id, seq, capability, args_json, args_hash, status, idempotency_key, attempts, result_state, result_summary FROM task_steps";

fn row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let status: String = r.get(3)?;
    let allowed: Option<String> = r.get(5)?;
    Ok(Task {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        title: r.get(2)?,
        status: TaskStatus::parse(&status).unwrap_or(TaskStatus::Paused),
        plan_version: r.get::<_, i64>(4)? as u32,
        allowed: allowed.and_then(|a| serde_json::from_str(&a).ok()),
        created_at: r.get::<_, i64>(6)? as u64,
        updated_at: r.get::<_, i64>(7)? as u64,
    })
}

fn row_to_step(r: &rusqlite::Row<'_>) -> rusqlite::Result<Step> {
    let args: String = r.get(4)?;
    let status: String = r.get(6)?;
    let state: Option<String> = r.get(9)?;
    Ok(Step {
        id: r.get(0)?,
        task_id: r.get(1)?,
        seq: r.get::<_, i64>(2)? as u32,
        capability: r.get(3)?,
        args: serde_json::from_str(&args).unwrap_or(Value::Null),
        args_hash: r.get(5)?,
        status: StepStatus::parse(&status).unwrap_or(StepStatus::OutcomeUnknown),
        idempotency_key: r.get(7)?,
        attempts: r.get::<_, i64>(8)? as u32,
        result_state: state.as_deref().and_then(rs_from_str),
        result_summary: r.get(10)?,
        depends_on: vec![],
    })
}

fn deps_of(db: &Connection, step_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut st = db.prepare_cached("SELECT depends_on FROM task_deps WHERE step_id = ?1")?;
    let rows = st.query_map([step_id], |r| r.get(0))?;
    rows.collect()
}

fn idem_key(task_id: &str, seq: usize, args_hash: &str) -> String {
    format!("{task_id}:{seq}:{}", &args_hash[..16.min(args_hash.len())])
}

/// Arguments as written to the trace: text values go through the recorder's
/// content policy (hash by default), everything else is kept.
fn trace_args(rec: &Recorder, v: &Value) -> Value {
    match v {
        Value::String(s) => rec.content(s),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), trace_args(rec, x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|x| trace_args(rec, x)).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests;
