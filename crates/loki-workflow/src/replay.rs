//! Deterministic replay of a traced task (PLAN.md §7c).
//!
//! The plan, every tool outcome, every reconcile result and every approval
//! answer are read back from a trace file. The task is then re-run in a fresh
//! in-memory engine whose capabilities are *scripted*: they return the
//! recorded outcomes and touch nothing real. The engine's decisions (step and
//! task end states) are compared with the recorded ones.

use crate::{Engine, ScriptedApprover, StepSpec};
use anyhow::{Context, Result};
use async_trait::async_trait;
use loki_kernel::Answer;
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Reconciled, Registry, ResultState};
use loki_trace::{Recorder, TraceEvent};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Script {
    seq_of: HashMap<String, u32>,
    outcomes: HashMap<u32, VecDeque<Outcome>>,
    reconciles: HashMap<u32, VecDeque<Reconciled>>,
}

type Shared = Arc<Mutex<Script>>;

struct Scripted {
    spec: CapabilitySpec,
    script: Shared,
}

#[async_trait]
impl Capability for Scripted {
    fn spec(&self) -> &CapabilitySpec {
        &self.spec
    }

    async fn execute(&self, ctx: &ExecCtx, _args: &Value) -> Outcome {
        let mut s = self.script.lock().unwrap();
        let seq = s.seq_of.get(&ctx.step_id).copied();
        seq.and_then(|q| s.outcomes.get_mut(&q).and_then(|v| v.pop_front()))
            .unwrap_or_else(|| Outcome::unknown("no recorded outcome for this attempt"))
    }

    async fn reconcile(&self, ctx: &ExecCtx, _args: &Value) -> Reconciled {
        let mut s = self.script.lock().unwrap();
        let seq = s.seq_of.get(&ctx.step_id).copied();
        seq.and_then(|q| s.reconciles.get_mut(&q).and_then(|v| v.pop_front())).unwrap_or(Reconciled::Unknown)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayRow {
    pub seq: u32,
    pub capability: String,
    pub recorded: Option<String>,
    pub replayed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    pub recorded_task_id: String,
    pub recorded_status: Option<String>,
    pub replayed_status: String,
    pub rows: Vec<ReplayRow>,
    pub approvals_replayed: usize,
    /// Real side effects performed during replay. Always 0: tools are scripted.
    pub real_side_effects: usize,
}

impl ReplayReport {
    /// Same decisions as the recorded run.
    pub fn reproduced(&self) -> bool {
        self.recorded_status.as_deref() == Some(self.replayed_status.as_str())
            && self.rows.iter().all(|r| r.recorded.as_deref() == Some(r.replayed.as_str()))
    }

    pub fn render(&self) -> String {
        let mut out = format!("replay of task {}\n", self.recorded_task_id);
        out.push_str(&format!("{:>4}  {:<22} {:<18} {:<18}\n", "seq", "capability", "recorded", "replayed"));
        for r in &self.rows {
            let rec = r.recorded.as_deref().unwrap_or("(none)");
            let mark = if r.recorded.as_deref() == Some(r.replayed.as_str()) { "✓" } else { "✗" };
            out.push_str(&format!("{:>4}  {:<22} {:<18} {:<18} {mark}\n", r.seq, r.capability, rec, r.replayed));
        }
        out.push_str(&format!(
            "task: recorded {} · replayed {} · approvals replayed {} · real side effects {}\n",
            self.recorded_status.as_deref().unwrap_or("(none: run did not finish)"),
            self.replayed_status,
            self.approvals_replayed,
            self.real_side_effects
        ));
        out.push_str(if self.reproduced() { "REPRODUCED: same decisions as the recorded run\n" } else { "DIVERGED: see ✗ rows\n" });
        out
    }
}

/// Replay the task recorded in `events`. `reg` supplies the real capability
/// specs (risk, retry policy); their executors are never called.
pub async fn replay(events: &[TraceEvent], reg: &Registry) -> Result<ReplayReport> {
    let created = events
        .iter()
        .find(|e| e.kind == "task_created")
        .context("this trace has no task_created event; replay needs the run that created the task")?;
    let recorded_task_id = created.data["task_id"].as_str().unwrap_or_default().to_string();
    let steps_v = created.data["steps"].as_array().context("task_created has no steps")?;

    let mut plan = Vec::new();
    let mut names = BTreeSet::new();
    for s in steps_v {
        let cap = s["capability"].as_str().context("step without capability")?.to_string();
        let deps = s["depends_on"].as_array().map(|a| a.iter().filter_map(|d| d.as_u64()).map(|d| d as usize).collect()).unwrap_or_default();
        names.insert(cap.clone());
        plan.push(StepSpec { capability: cap, args: untrace_args(&s["args"]), depends_on: deps });
    }
    let allowed: Option<Vec<String>> = serde_json::from_value(created.data["allowed"].clone()).ok().flatten();

    let mut script = Script::default();
    let mut answers = VecDeque::new();
    let mut recorded_final: HashMap<u32, String> = HashMap::new();
    let mut recorded_status = None;
    for e in events {
        let seq = e.data["seq"].as_u64().map(|s| s as u32);
        match e.kind.as_str() {
            "step_outcome" => {
                let state: ResultState = serde_json::from_value(e.data["state"].clone()).unwrap_or(ResultState::Unknown);
                let o = Outcome {
                    state,
                    summary: e.data["summary"].as_str().unwrap_or_default().to_string(),
                    retryable: e.data["retryable"].as_bool().unwrap_or(false),
                };
                if let Some(seq) = seq {
                    script.outcomes.entry(seq).or_default().push_back(o);
                }
            }
            "reconciled" | "recovered" => {
                if let (Some(seq), Ok(r)) = (seq, serde_json::from_value::<Reconciled>(e.data["result"].clone())) {
                    script.reconciles.entry(seq).or_default().push_back(r);
                }
            }
            "approval_answered" => {
                answers.push_back(serde_json::from_value::<Answer>(e.data["answer"].clone()).unwrap_or(Answer::Timeout));
            }
            "task_finished" => {
                recorded_status = e.data["status"].as_str().map(String::from);
                for s in e.data["steps"].as_array().into_iter().flatten() {
                    if let (Some(q), Some(st)) = (s["seq"].as_u64(), s["status"].as_str()) {
                        recorded_final.insert(q as u32, st.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let shared: Shared = Arc::new(Mutex::new(script));
    let mut sreg = Registry::new();
    for name in &names {
        let real = reg.get(name).with_context(|| format!("capability '{name}' from the trace is not registered"))?;
        let mut spec = real.spec().clone();
        spec.retry.backoff_ms = 0;
        sreg.register(Arc::new(Scripted { spec, script: shared.clone() }))?;
    }

    // Approvals never expire during replay: timing is not what's under test.
    let engine = Engine::open_in_memory(Arc::new(sreg))?.with_approval_ttl(u64::MAX / 4);
    let rec = Recorder::disabled();
    let tid = engine.create_task("replay", "replay", plan, allowed, &rec)?;
    {
        let mut s = shared.lock().unwrap();
        for st in engine.steps(&tid)? {
            s.seq_of.insert(st.id.clone(), st.seq);
        }
    }
    let approvals_replayed = answers.len();
    let approver = ScriptedApprover::new(answers);
    let status = engine.run(&tid, &approver, &rec).await?;

    let rows = engine
        .steps(&tid)?
        .into_iter()
        .map(|s| ReplayRow { seq: s.seq, capability: s.capability, recorded: recorded_final.get(&s.seq).cloned(), replayed: s.status.to_string() })
        .collect();
    Ok(ReplayReport {
        recorded_task_id,
        recorded_status,
        replayed_status: status.to_string(),
        rows,
        approvals_replayed,
        real_side_effects: 0,
    })
}

/// Undo `trace_args`: content objects become their (redacted) text if raw
/// capture was on, otherwise a placeholder.
fn untrace_args(v: &Value) -> Value {
    match v {
        Value::Object(m) if m.contains_key("sha256") && m.contains_key("chars") => {
            m.get("text").cloned().unwrap_or_else(|| Value::String("[redacted]".into()))
        }
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), untrace_args(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(untrace_args).collect()),
        other => other.clone(),
    }
}
