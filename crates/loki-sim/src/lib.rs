//! Simulated capabilities. They act on a fake "world" kept as JSONL files
//! (outbox, notes, deleted files, payments), so the workflow engine can be
//! tested end to end, including real process crashes, with no real side
//! effects.
//!
//! Crash injection: set `LOKI_SIM_CRASH=before_send` or `after_send` and
//! `sim.message.send` exits the process at that point (exit code 86).

use async_trait::async_trait;
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Param, Reconciled, Registry, RetryPolicy, Risk};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const CRASH_ENV: &str = "LOKI_SIM_CRASH";
pub const CRASH_EXIT_CODE: i32 = 86;

/// File-backed fake world.
pub struct SimWorld {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl SimWorld {
    pub fn open(dir: &Path) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(dir)?;
        Ok(Arc::new(Self { dir: dir.to_path_buf(), lock: Mutex::new(()) }))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.jsonl"))
    }

    /// Append a record and flush it to disk before returning.
    pub fn append(&self, name: &str, rec: &Value) -> anyhow::Result<()> {
        let _g = self.lock.lock().unwrap();
        let mut f = OpenOptions::new().create(true).append(true).open(self.file(name))?;
        writeln!(f, "{rec}")?;
        f.sync_all()?;
        Ok(())
    }

    pub fn records(&self, name: &str) -> Vec<Value> {
        let _g = self.lock.lock().unwrap();
        let Ok(f) = std::fs::File::open(self.file(name)) else { return vec![] };
        BufReader::new(f).lines().map_while(|l| l.ok()).filter_map(|l| serde_json::from_str(&l).ok()).collect()
    }

    pub fn find_key(&self, name: &str, key: &str) -> Option<Value> {
        self.records(name).into_iter().find(|r| r["key"] == key)
    }
}

fn crash_point(at: &str) {
    if std::env::var(CRASH_ENV).ok().as_deref() == Some(at) {
        eprintln!("[sim] injected crash at {at}");
        std::process::exit(CRASH_EXIT_CODE);
    }
}

fn spec(name: &str, description: &str, risk: Risk, params: Vec<Param>, target: Option<&str>) -> CapabilitySpec {
    CapabilitySpec {
        name: name.into(),
        version: 1,
        description: description.into(),
        risk,
        params,
        timeout_ms: 5_000,
        retry: RetryPolicy { max_attempts: 3, backoff_ms: 10 },
        online: false,
        target_param: target.map(String::from),
    }
}

/// R0: read the clock.
pub struct TimeRead(CapabilitySpec);

#[async_trait]
impl Capability for TimeRead {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, _args: &Value) -> Outcome {
        Outcome::verified(format!("time is {} ms", loki_core::now_ms()))
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone // read-only: always safe to repeat
    }
}

/// R1: append a note. Idempotent by key.
pub struct NoteAppend(CapabilitySpec, Arc<SimWorld>);

#[async_trait]
impl Capability for NoteAppend {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome {
        if self.1.find_key("notes", &ctx.idempotency_key).is_some() {
            return Outcome::verified("note already saved");
        }
        match self.1.append("notes", &json!({ "key": ctx.idempotency_key, "text": args["text"] })) {
            Ok(()) => Outcome::verified("note saved"),
            Err(e) => Outcome::failed(format!("could not save note: {e}"), true),
        }
    }
    async fn reconcile(&self, ctx: &ExecCtx, _args: &Value) -> Reconciled {
        match self.1.find_key("notes", &ctx.idempotency_key) {
            Some(_) => Reconciled::Done { outcome: Outcome::verified("note found after restart") },
            None => Reconciled::NotDone,
        }
    }
}

/// R3: send a message. Deliberately NOT idempotent on its own, like a real
/// mail/chat API: calling it twice sends twice. The engine must prevent that.
pub struct MessageSend(CapabilitySpec, Arc<SimWorld>);

#[async_trait]
impl Capability for MessageSend {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome {
        crash_point("before_send");
        let rec = json!({ "key": ctx.idempotency_key, "to": args["to"], "text": args["text"], "attempt": ctx.attempt });
        if let Err(e) = self.1.append("outbox", &rec) {
            return Outcome::failed(format!("send failed: {e}"), true);
        }
        crash_point("after_send");
        // Verify against the "sent folder".
        match self.1.find_key("outbox", &ctx.idempotency_key) {
            Some(_) => Outcome::verified(format!("message sent to {}", args["to"].as_str().unwrap_or("?"))),
            None => Outcome::unknown("sent, but not found in sent folder"),
        }
    }
    async fn reconcile(&self, ctx: &ExecCtx, args: &Value) -> Reconciled {
        match self.1.find_key("outbox", &ctx.idempotency_key) {
            Some(_) => Reconciled::Done {
                outcome: Outcome::verified(format!("found in sent folder: message to {}", args["to"].as_str().unwrap_or("?"))),
            },
            None => Reconciled::NotDone,
        }
    }
}

/// R3: delete a file (fake).
pub struct FileDelete(CapabilitySpec, Arc<SimWorld>);

#[async_trait]
impl Capability for FileDelete {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome {
        match self.1.append("deleted", &json!({ "key": ctx.idempotency_key, "path": args["path"] })) {
            Ok(()) => Outcome::verified("file deleted"),
            Err(e) => Outcome::failed(format!("delete failed: {e}"), false),
        }
    }
    async fn reconcile(&self, ctx: &ExecCtx, _args: &Value) -> Reconciled {
        match self.1.find_key("deleted", &ctx.idempotency_key) {
            Some(_) => Reconciled::Done { outcome: Outcome::verified("file already deleted") },
            None => Reconciled::NotDone,
        }
    }
}

/// R4: pay (fake). Result is "submitted", never claimed as verified.
pub struct Payment(CapabilitySpec, Arc<SimWorld>);

#[async_trait]
impl Capability for Payment {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome {
        match self.1.append("payments", &json!({ "key": ctx.idempotency_key, "to": args["to"], "amount": args["amount"] })) {
            Ok(()) => Outcome {
                state: loki_registry::ResultState::SubmittedUnverified,
                summary: "payment submitted; bank confirmation not verified".into(),
                retryable: false,
            },
            Err(e) => Outcome::failed(format!("payment failed: {e}"), false),
        }
    }
    async fn reconcile(&self, ctx: &ExecCtx, _args: &Value) -> Reconciled {
        // A real bank can't always tell us: only "found" is trusted.
        match self.1.find_key("payments", &ctx.idempotency_key) {
            Some(_) => Reconciled::Done {
                outcome: Outcome {
                    state: loki_registry::ResultState::SubmittedUnverified,
                    summary: "payment record found".into(),
                    retryable: false,
                },
            },
            None => Reconciled::Unknown,
        }
    }
}

/// R1: fails `fail_times` times (retryable), then succeeds. For retry tests.
pub struct Flaky(CapabilitySpec);

#[async_trait]
impl Capability for Flaky {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, ctx: &ExecCtx, args: &Value) -> Outcome {
        let fail_times = args["fail_times"].as_i64().unwrap_or(0).max(0) as u32;
        if ctx.attempt <= fail_times {
            Outcome::failed(format!("flaky failure on attempt {}", ctx.attempt), true)
        } else {
            Outcome::verified(format!("ok on attempt {}", ctx.attempt))
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

/// Register every simulated capability.
pub fn register_all(reg: &mut Registry, world: Arc<SimWorld>) -> anyhow::Result<()> {
    reg.register(Arc::new(TimeRead(spec("sim.time.read", "Read the current time", Risk::R0, vec![], None))))?;
    reg.register(Arc::new(NoteAppend(
        spec("sim.note.append", "Append a note", Risk::R1, vec![Param::text("text", "note text", 2000)], None),
        world.clone(),
    )))?;
    reg.register(Arc::new(MessageSend(
        spec(
            "sim.message.send",
            "Send a message to a contact",
            Risk::R3,
            vec![Param::text("to", "recipient", 120), Param::text("text", "message body", 2000)],
            Some("to"),
        ),
        world.clone(),
    )))?;
    reg.register(Arc::new(FileDelete(
        spec("sim.file.delete", "Delete a file", Risk::R3, vec![Param::text("path", "file path", 400)], Some("path")),
        world.clone(),
    )))?;
    reg.register(Arc::new(Payment(
        spec(
            "sim.payment.send",
            "Send a payment",
            Risk::R4,
            vec![Param::text("to", "payee", 120), Param::int("amount", "amount in rupees")],
            Some("to"),
        ),
        world,
    )))?;
    reg.register(Arc::new(Flaky(spec(
        "sim.flaky",
        "Fails N times then succeeds",
        Risk::R1,
        vec![Param::int("fail_times", "failures before success")],
        None,
    ))))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> Arc<SimWorld> {
        SimWorld::open(&std::env::temp_dir().join(format!("loki-sim-{}", loki_core::new_id()))).unwrap()
    }

    fn ctx(key: &str, attempt: u32) -> ExecCtx {
        ExecCtx { task_id: "t".into(), step_id: "s".into(), idempotency_key: key.into(), attempt }
    }

    #[tokio::test]
    async fn send_is_not_idempotent_but_reconcile_finds_it() {
        let w = world();
        let mut reg = Registry::new();
        register_all(&mut reg, w.clone()).unwrap();
        let send = reg.get("sim.message.send").unwrap();
        let args = json!({ "to": "Ravi", "text": "hi" });
        assert_eq!(send.reconcile(&ctx("k1", 1), &args).await, Reconciled::NotDone);
        assert!(send.execute(&ctx("k1", 1), &args).await.state.is_success());
        assert!(matches!(send.reconcile(&ctx("k1", 1), &args).await, Reconciled::Done { .. }));
        send.execute(&ctx("k1", 2), &args).await;
        assert_eq!(w.records("outbox").len(), 2, "raw tool really double-sends");
    }

    #[tokio::test]
    async fn note_is_idempotent() {
        let w = world();
        let mut reg = Registry::new();
        register_all(&mut reg, w.clone()).unwrap();
        let note = reg.get("sim.note.append").unwrap();
        let args = json!({ "text": "x" });
        note.execute(&ctx("n", 1), &args).await;
        note.execute(&ctx("n", 2), &args).await;
        assert_eq!(w.records("notes").len(), 1);
    }

    #[tokio::test]
    async fn flaky_fails_then_succeeds() {
        let mut reg = Registry::new();
        register_all(&mut reg, world()).unwrap();
        let f = reg.get("sim.flaky").unwrap();
        let args = json!({ "fail_times": 2 });
        assert!(f.execute(&ctx("f", 1), &args).await.retryable);
        assert!(f.execute(&ctx("f", 2), &args).await.retryable);
        assert!(f.execute(&ctx("f", 3), &args).await.state.is_success());
    }
}
