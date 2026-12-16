//! Memory as capabilities, so it goes through the same kernel, approvals
//! and trace as everything else. Forgetting is R3: it asks first.

use crate::{Layer, MemoryStore, Origin};
use async_trait::async_trait;
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Param, Reconciled, Registry, RetryPolicy, Risk};
use serde_json::Value;
use std::sync::Arc;

fn spec(name: &str, description: &str, risk: Risk, params: Vec<Param>) -> CapabilitySpec {
    CapabilitySpec {
        name: name.into(),
        version: 1,
        description: description.into(),
        risk,
        params,
        timeout_ms: 5_000,
        retry: RetryPolicy { max_attempts: 1, backoff_ms: 0 },
        online: false,
        target_param: None,
    }
}

fn arg<'a>(a: &'a Value, k: &str) -> &'a str {
    a.get(k).and_then(Value::as_str).unwrap_or("")
}

fn sentence(s: &str) -> String {
    let t = s.trim().trim_end_matches('.');
    format!("{t}.")
}

pub struct Remember(CapabilitySpec, Arc<MemoryStore>);
pub struct Recall(CapabilitySpec, Arc<MemoryStore>);
pub struct Forget(CapabilitySpec, Arc<MemoryStore>);

pub fn register_all(reg: &mut Registry, store: Arc<MemoryStore>) -> anyhow::Result<()> {
    reg.register(Arc::new(Remember(
        spec(
            "memory.remember",
            "Remember something the user told you about themselves, people or preferences. Never secrets.",
            Risk::R1,
            vec![Param::text("text", "The fact, in the user's words", 300)],
        ),
        store.clone(),
    )))?;
    reg.register(Arc::new(Recall(
        spec(
            "memory.recall",
            "Look up what the user told you. Empty topic = most recent.",
            Risk::R0,
            vec![
                Param::text("topic", "What to look up, e.g. a name", 100).optional(),
                Param::text("layer", "entity, preference, semantic or episodic", 12).optional(),
            ],
        ),
        store.clone(),
    )))?;
    reg.register(Arc::new(Forget(
        spec(
            "memory.forget",
            "Forget everything about a topic (or 'everything'). Deletion, so it asks first.",
            Risk::R3,
            vec![Param::text("topic", "Topic, memory id, or everything", 100)],
        ),
        store,
    )))?;
    Ok(())
}

#[async_trait]
impl Capability for Remember {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        match self.1.remember(arg(args, "text"), Origin::Said, None) {
            Ok(r) => match r.replaced {
                Some(old) => Outcome::verified(format!("Updated. {} Before, it was: {}", sentence(&r.memory.spoken()), sentence(&old.spoken()))),
                None => Outcome::verified(format!("Got it. {}", sentence(&r.memory.spoken()))),
            },
            Err(e) => Outcome::failed(e.to_string(), false),
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, args: &Value) -> Reconciled {
        let t = arg(args, "text").trim().trim_end_matches('.').to_lowercase();
        match self.1.list() {
            Ok(all) if all.iter().any(|m| m.text.trim_end_matches('.').to_lowercase() == t) => Reconciled::Done { outcome: Outcome::verified("Already remembered.") },
            Ok(_) => Reconciled::NotDone,
            Err(_) => Reconciled::Unknown,
        }
    }
}

#[async_trait]
impl Capability for Recall {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let topic = arg(args, "topic");
        let layer = Layer::parse(arg(args, "layer"));
        let k = if layer == Some(Layer::Episodic) { 5 } else { 3 };
        match self.1.recall(topic, k, layer) {
            Ok(hits) if hits.is_empty() => {
                let what = if topic.trim().is_empty() { "that".to_string() } else { topic.trim().to_string() };
                Outcome::verified(format!("I don't know anything about {what} yet."))
            }
            Ok(hits) => {
                let said: Vec<String> = hits.iter().filter(|m| m.origin != crate::Origin::Inferred).map(|m| sentence(&m.spoken())).collect();
                let guessed: Vec<String> = hits.iter().filter(|m| m.origin == crate::Origin::Inferred).map(|m| m.spoken()).collect();
                let mut out = String::new();
                if layer == Some(Layer::Episodic) {
                    out.push_str(&format!("Recently: {}", said.join(" ")));
                } else if !said.is_empty() {
                    out.push_str(&format!("You told me: {}", said.join(" ")));
                }
                for g in guessed {
                    out.push_str(&format!(" I think {g}, but I'm not sure."));
                }
                Outcome::verified(out.trim().to_string())
            }
            Err(e) => Outcome::failed(format!("memory error: {e}"), true),
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

#[async_trait]
impl Capability for Forget {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let topic = arg(args, "topic");
        match self.1.forget(topic) {
            Ok(r) if r.removed.is_empty() => Outcome::verified(format!("There was nothing about {} to forget.", topic.trim())),
            Ok(r) if r.verified => {
                let n = r.removed.len();
                Outcome::verified(format!("Forgotten: {} {} about {}. Checked, it's gone everywhere.", n, if n == 1 { "thing" } else { "things" }, topic.trim()))
            }
            Ok(r) => Outcome::unknown(format!("I deleted {} things, but some trace of it is still there.", r.removed.len())),
            Err(e) => Outcome::failed(format!("memory error: {e}"), true),
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, args: &Value) -> Reconciled {
        // Forgetting twice is harmless; just check nothing is left.
        match self.1.recall(arg(args, "topic"), 1, None) {
            Ok(v) if v.is_empty() => Reconciled::Done { outcome: Outcome::verified("Already forgotten.") },
            Ok(_) => Reconciled::NotDone,
            Err(_) => Reconciled::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> ExecCtx {
        ExecCtx { task_id: "t".into(), step_id: "s".into(), idempotency_key: "k".into(), attempt: 1 }
    }

    #[tokio::test]
    async fn remember_recall_forget_through_the_registry() {
        let mut reg = Registry::new();
        let store = Arc::new(MemoryStore::open_in_memory().unwrap());
        register_all(&mut reg, store).unwrap();
        assert_eq!(reg.get("memory.forget").unwrap().spec().risk, Risk::R3);
        let run = |c: &str, a: Value| {
            let cap = reg.get(c).unwrap();
            async move { cap.execute(&ctx(), &a).await.summary }
        };
        assert_eq!(run("memory.remember", json!({"text": "Ravi is my manager"})).await, "Got it. Ravi is your manager.");
        assert_eq!(run("memory.recall", json!({"topic": "ravi"})).await, "You told me: Ravi is your manager.");
        assert_eq!(run("memory.forget", json!({"topic": "ravi"})).await, "Forgotten: 1 thing about ravi. Checked, it's gone everywhere.");
        assert_eq!(run("memory.recall", json!({"topic": "ravi"})).await, "I don't know anything about ravi yet.");
        assert!(run("memory.remember", json!({"text": "my password is x"})).await.contains("don't keep passwords"));
    }
}
