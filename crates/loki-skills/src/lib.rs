//! Skills: teach Loki a routine once, replay it any time with no LLM call.
//!
//! ```text
//! you:  Hey Loki, learn a skill called standup note
//! you:  open notepad and type Standup: yesterday, today, blockers
//! you:  press ctrl+s
//! you:  save the skill
//! ...
//! you:  standup note                      → replays all three steps
//! you:  standup note with Demo at 5 pm    → same, typing "Demo at 5 pm"
//! ```
//!
//! A skill is the exact list of steps that ran successfully while you were
//! teaching. Replays go through the same workflow, so every step is
//! checked again and anything risky still asks first. The first typed
//! text is the skill's one slot: "<name> with <text>" fills it.

use anyhow::{bail, Result};
use async_trait::async_trait;
use loki_registry::{Capability, CapabilitySpec, ExecCtx, Outcome, Param, Reconciled, Registry, RetryPolicy, Risk};
use loki_workflow::StepSpec;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillStep {
    pub capability: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub steps: Vec<SkillStep>,
    pub created_ms: u64,
    pub uses: u64,
}

impl Skill {
    /// The text slot (first typed text), if the skill has one.
    pub fn slot(&self) -> Option<&str> {
        self.steps.iter().find(|s| s.capability == "keyboard.type").and_then(|s| s.args.get("text")).and_then(Value::as_str)
    }

    /// Steps to run, with the slot filled if `text` is given.
    pub fn instantiate(&self, text: Option<&str>) -> Vec<StepSpec> {
        let mut filled = false;
        self.steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let mut args = s.args.clone();
                if let (Some(t), false, "keyboard.type") = (text, filled, s.capability.as_str()) {
                    args["text"] = Value::String(t.to_string());
                    filled = true;
                }
                let deps = if i == 0 { vec![] } else { vec![i - 1] };
                StepSpec::new(&s.capability, args).after(&deps)
            })
            .collect()
    }
}

/// Steps worth keeping in a skill (actions, not look-ups or bookkeeping).
pub fn keep_step(capability: &str) -> bool {
    !(capability.starts_with("screen.") || capability.starts_with("memory.") || capability.starts_with("skill."))
}

pub struct SkillStore {
    db: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS skills (
    name TEXT PRIMARY KEY,
    steps TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    uses INTEGER NOT NULL DEFAULT 0
);";

pub fn clean_name(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .filter(|w| !matches!(*w, "skill" | "routine"))
        .collect::<Vec<_>>()
        .join(" ")
}

impl SkillStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db) })
    }

    pub fn open_in_memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db) })
    }

    /// Save (or replace) a skill from the steps that ran while teaching.
    pub fn save(&self, name: &str, steps: &[StepSpec]) -> Result<Skill> {
        let name = clean_name(name);
        if name.len() < 2 || name.len() > 40 {
            bail!("a skill needs a short name, like 'standup note'");
        }
        let steps: Vec<SkillStep> = steps.iter().filter(|s| keep_step(&s.capability)).map(|s| SkillStep { capability: s.capability.clone(), args: s.args.clone() }).collect();
        if steps.is_empty() {
            bail!("nothing to save yet; do the steps first, then say save the skill");
        }
        if steps.len() > 30 {
            bail!("that's too many steps for one skill (30 max)");
        }
        let now = loki_core::now_ms();
        self.db.lock().unwrap().execute(
            "INSERT INTO skills (name, steps, created_ms, uses) VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(name) DO UPDATE SET steps = excluded.steps, created_ms = excluded.created_ms, uses = 0",
            params![name, serde_json::to_string(&steps)?, now as i64],
        )?;
        Ok(Skill { name, steps, created_ms: now, uses: 0 })
    }

    fn row(r: &rusqlite::Row) -> rusqlite::Result<Skill> {
        let steps: String = r.get(1)?;
        Ok(Skill {
            name: r.get(0)?,
            steps: serde_json::from_str(&steps).unwrap_or_default(),
            created_ms: r.get::<_, i64>(2)? as u64,
            uses: r.get::<_, i64>(3)? as u64,
        })
    }

    pub fn get(&self, name: &str) -> Result<Option<Skill>> {
        Ok(self.db.lock().unwrap().query_row("SELECT name, steps, created_ms, uses FROM skills WHERE name = ?1", [clean_name(name)], Self::row).optional()?)
    }

    pub fn list(&self) -> Result<Vec<Skill>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT name, steps, created_ms, uses FROM skills ORDER BY uses DESC, name")?;
        let v = st.query_map([], Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    pub fn delete(&self, name: &str) -> Result<bool> {
        Ok(self.db.lock().unwrap().execute("DELETE FROM skills WHERE name = ?1", [clean_name(name)])? > 0)
    }

    pub fn record_use(&self, name: &str) -> Result<()> {
        self.db.lock().unwrap().execute("UPDATE skills SET uses = uses + 1 WHERE name = ?1", [name])?;
        Ok(())
    }

    /// Does this command invoke a skill? Accepts "<name>", "run <name>",
    /// "do my <name> skill", and "... with <text>" to fill the slot.
    /// The text after "with" keeps its original casing.
    pub fn find(&self, command: &str) -> Result<Option<(Skill, Option<String>)>> {
        let skills = self.list()?;
        if skills.is_empty() {
            return Ok(None);
        }
        let raw = command.trim().trim_end_matches(['.', '!', '?']).trim();
        let lower = raw.to_lowercase();
        let (head, text) = match lower.find(" with ") {
            Some(i) => (&lower[..i], Some(raw[i + 6..].trim().to_string()).filter(|t| !t.is_empty())),
            None => (lower.as_str(), None),
        };
        let mut head = clean_name(head);
        for verb in ["run ", "do ", "start ", "play ", "use "] {
            if let Some(rest) = head.strip_prefix(verb) {
                head = rest.to_string();
                break;
            }
        }
        for article in ["the ", "my "] {
            if let Some(rest) = head.strip_prefix(article) {
                head = rest.to_string();
            }
        }
        Ok(skills.into_iter().find(|s| s.name == head).map(|s| (s, text)))
    }
}

// ------------------------------------------------------------- capabilities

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

pub struct ListSkills(CapabilitySpec, Arc<SkillStore>);
pub struct DeleteSkill(CapabilitySpec, Arc<SkillStore>);

pub fn register_all(reg: &mut Registry, store: Arc<SkillStore>) -> Result<()> {
    reg.register(Arc::new(ListSkills(spec("skill.list", "List the skills the user has taught.", Risk::R0, vec![]), store.clone())))?;
    reg.register(Arc::new(DeleteSkill(
        spec("skill.delete", "Delete a taught skill. Deletion, so it asks first.", Risk::R3, vec![Param::text("name", "Skill name", 40)]),
        store,
    )))?;
    Ok(())
}

#[async_trait]
impl Capability for ListSkills {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, _args: &Value) -> Outcome {
        match self.1.list() {
            Ok(v) if v.is_empty() => Outcome::verified("You haven't taught me any skills yet. Say: learn a skill called, and a name."),
            Ok(v) => {
                let names: Vec<String> = v.iter().map(|s| s.name.clone()).collect();
                Outcome::verified(format!("I know {} {}: {}.", names.len(), if names.len() == 1 { "skill" } else { "skills" }, names.join(", ")))
            }
            Err(e) => Outcome::failed(format!("skills error: {e}"), true),
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, _args: &Value) -> Reconciled {
        Reconciled::NotDone
    }
}

#[async_trait]
impl Capability for DeleteSkill {
    fn spec(&self) -> &CapabilitySpec {
        &self.0
    }
    async fn execute(&self, _ctx: &ExecCtx, args: &Value) -> Outcome {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        match self.1.delete(name) {
            Ok(true) => match self.1.get(name) {
                Ok(None) => Outcome::verified(format!("Deleted the {} skill.", clean_name(name))),
                _ => Outcome::unknown("I tried to delete it, but it's still there."),
            },
            Ok(false) => Outcome::verified(format!("There's no skill called {}.", clean_name(name))),
            Err(e) => Outcome::failed(format!("skills error: {e}"), true),
        }
    }
    async fn reconcile(&self, _ctx: &ExecCtx, args: &Value) -> Reconciled {
        match self.1.get(args.get("name").and_then(Value::as_str).unwrap_or("")) {
            Ok(None) => Reconciled::Done { outcome: Outcome::verified("Already deleted.") },
            Ok(Some(_)) => Reconciled::NotDone,
            Err(_) => Reconciled::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn taught() -> Vec<StepSpec> {
        vec![
            StepSpec::new("app.open", json!({"app": "notepad"})),
            StepSpec::new("keyboard.type", json!({"text": "Standup: yesterday, today, blockers", "window": "Notepad"})),
            StepSpec::new("screen.read", json!({})),
            StepSpec::new("keyboard.press", json!({"keys": "ctrl+s", "window": "Notepad"})),
        ]
    }

    #[test]
    fn save_find_and_fill_the_slot() {
        let s = SkillStore::open_in_memory().unwrap();
        let sk = s.save("Standup Note skill", &taught()).unwrap();
        assert_eq!(sk.name, "standup note");
        assert_eq!(sk.steps.len(), 3, "look-ups are not part of a skill");

        let (found, text) = s.find("run my standup note").unwrap().unwrap();
        assert_eq!(found.name, "standup note");
        assert_eq!(text, None);
        let steps = found.instantiate(None);
        assert_eq!(steps[1].args["text"], "Standup: yesterday, today, blockers");
        assert_eq!(steps[2].depends_on, vec![1]);

        let (found, text) = s.find("Standup note with Demo at 5 PM.").unwrap().unwrap();
        assert_eq!(text.as_deref(), Some("Demo at 5 PM"));
        assert_eq!(found.instantiate(text.as_deref())[1].args["text"], "Demo at 5 PM");

        assert!(s.find("standup").unwrap().is_none(), "names match exactly");
        assert!(s.find("open notepad").unwrap().is_none());
    }

    #[test]
    fn bad_saves_and_delete() {
        let s = SkillStore::open_in_memory().unwrap();
        assert!(s.save("x", &taught()).is_err());
        assert!(s.save("only reads", &[StepSpec::new("screen.read", json!({}))]).is_err());
        s.save("standup note", &taught()).unwrap();
        s.record_use("standup note").unwrap();
        assert_eq!(s.get("standup note").unwrap().unwrap().uses, 1);
        assert!(s.delete("Standup Note").unwrap());
        assert!(s.list().unwrap().is_empty());
    }
}
