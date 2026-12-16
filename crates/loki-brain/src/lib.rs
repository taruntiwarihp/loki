//! Loki's brain.
//!
//! 1. **Grammar** (`grammar.rs`): direct commands become a plan instantly,
//!    with no LLM involved.
//! 2. **Planner**: anything else goes to the LLM, which may only answer or
//!    propose steps using registered capabilities. Every proposed step is
//!    validated against the registry before it can run. The model proposes,
//!    code decides.
//! 3. **Judge**: turns the workflow's step results into one short, honest
//!    spoken report. Unverified results are reported as unverified.
//! 4. **Repair**: if a step failed and the LLM is reachable, it gets one
//!    chance to propose a fixed plan.

pub mod grammar;

use anyhow::{anyhow, Context, Result};
use futures::StreamExt;
use loki_core::config::LlmConfig;
use loki_llm::{ChatRequest, Delta, Message};
use loki_registry::{Registry, ResultState};
use loki_workflow::{Step, StepSpec, StepStatus};
use serde_json::{json, Value};
use loki_memory::MemoryStore;
use loki_skills::SkillStore;
use regex::Regex;
use std::sync::Arc;

/// "learn a skill called X", "save the skill", "cancel learning".
pub fn parse_learn(text: &str) -> Option<Learn> {
    let t = grammar::strip_politeness(text).to_lowercase();
    let start = Regex::new(r"^(?:learn|teach you|record|start learning|start recording)\s+(?:a\s+)?(?:new\s+)?(?:skill|routine)\s+(?:called\s+|named\s+)?(.+)$|^learn this as\s+(.+)$").unwrap();
    if let Some(m) = start.captures(&t) {
        let n = m.get(1).or_else(|| m.get(2)).unwrap().as_str().trim();
        return Some(Learn::Start(n.to_string()));
    }
    if Regex::new(r"^(?:(?:save|finish|done with|stop recording)(?:\s+(?:the|this|that))?\s+(?:skill|routine)|done learning|stop learning|that's the skill|save it as a skill)$").unwrap().is_match(&t) {
        return Some(Learn::Save);
    }
    if Regex::new(r"^(?:cancel|discard|scrap)\s+(?:the\s+)?(?:learning|teaching|skill|recording)$").unwrap().is_match(&t) {
        return Some(Learn::Cancel);
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Grammar,
    /// A skill you taught, replayed with no LLM call.
    Skill(String),
    Llm,
}

/// Teaching a skill.
#[derive(Debug, Clone, PartialEq)]
pub enum Learn {
    Start(String),
    Save,
    Cancel,
}

#[derive(Debug, Clone)]
pub enum Planned {
    /// Run these steps.
    Steps { title: String, steps: Vec<StepSpec>, source: Source, say_first: Option<String> },
    /// Just say this.
    Reply(String),
    /// Start, save or cancel teaching a skill.
    Learn(Learn),
}

pub struct Brain {
    reg: Arc<Registry>,
    llm: LlmConfig,
    provider: Option<String>,
    memory: Option<Arc<MemoryStore>>,
    skills: Option<Arc<SkillStore>>,
    /// LLM requests made (for "skills replay with 0 LLM calls").
    pub llm_calls: std::sync::atomic::AtomicU64,
}

const OFFLINE: &str = "That one needs my language model, and it's offline right now. Direct commands still work, like: open Notepad and type hello.";

impl Brain {
    pub fn new(reg: Arc<Registry>, llm: LlmConfig, provider: Option<String>) -> Self {
        Self { reg, llm, provider, memory: None, skills: None, llm_calls: Default::default() }
    }

    pub fn with_memory(mut self, m: Arc<MemoryStore>) -> Self {
        self.memory = Some(m);
        self
    }

    pub fn with_skills(mut self, s: Arc<SkillStore>) -> Self {
        self.skills = Some(s);
        self
    }

    /// Order: teaching commands → your skills → direct commands →
    /// "who is X" from memory → the LLM (with relevant memories).
    pub async fn plan(&self, text: &str) -> Planned {
        if let Some(l) = parse_learn(text) {
            return Planned::Learn(l);
        }
        if let Some(store) = &self.skills {
            if let Ok(Some((skill, slot))) = store.find(&grammar::strip_politeness(text)) {
                let steps = skill.instantiate(slot.as_deref());
                return Planned::Steps { title: format!("skill: {}", skill.name), steps, source: Source::Skill(skill.name.clone()), say_first: None };
            }
        }
        if let Some(p) = grammar::parse(text) {
            return Planned::Steps { title: p.title, steps: p.steps, source: Source::Grammar, say_first: None };
        }
        if let Some(mem) = &self.memory {
            let q = grammar::strip_politeness(text);
            let who = Regex::new(r"(?i)^(?:who|what)(?: is|'s| are)\s+(.+)$").unwrap();
            if let Some(m) = who.captures(&q) {
                let topic = m[1].trim().to_string();
                if mem.recall(&topic, 1, None).is_ok_and(|v| !v.is_empty()) {
                    return Planned::Steps { title: q.clone(), steps: vec![StepSpec::new("memory.recall", json!({ "topic": topic }))], source: Source::Grammar, say_first: None };
                }
            }
        }
        match self.ask_planner(text, None).await {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("offline") || msg.contains("subscription") || msg.contains("API key") || msg.contains("starting") {
                    Planned::Reply(OFFLINE.into())
                } else {
                    Planned::Reply(format!("I couldn't work out a plan for that. {}", short(&msg, 140)))
                }
            }
        }
    }

    /// One repair attempt after failures. `None` if the LLM is unavailable
    /// or has nothing better.
    pub async fn repair(&self, text: &str, steps: &[Step]) -> Option<Planned> {
        let failed: Vec<String> = steps
            .iter()
            .filter(|s| matches!(s.status, StepStatus::Failed | StepStatus::OutcomeUnknown))
            .map(|s| format!("{} {} -> {}", s.capability, s.args, s.result_summary.clone().unwrap_or_default()))
            .collect();
        if failed.is_empty() {
            return None;
        }
        match self.ask_planner(text, Some(&failed.join("\n"))).await {
            Ok(p @ Planned::Steps { .. }) => Some(p),
            _ => None,
        }
    }

    fn system_prompt(&self) -> String {
        let tools: Vec<Value> = self.reg.specs().iter().map(|s| json!({ "name": s.name, "description": s.description, "risk": s.risk.to_string(), "args": s.tool_json()["parameters"] })).collect();
        format!(
            "You are Loki's planner on a Windows laptop. Reply with ONE JSON object and nothing else.\n\
             Either {{\"say\": \"short spoken answer\"}} for questions and chat,\n\
             or {{\"title\": \"short task title\", \"say\": \"optional one-line heads-up\", \"steps\": [{{\"capability\": \"name\", \"args\": {{...}}}}]}} to act.\n\
             Only use these capabilities, with exactly their args:\n{}\n\
             Rules: steps run in order; keep plans short; never invent capabilities; spoken text is one or two short sentences, no markdown.",
            serde_json::to_string_pretty(&tools).unwrap_or_default()
        )
    }

    /// Memories relevant to the request, labelled by where they came from.
    fn memory_context(&self, text: &str) -> String {
        let Some(mem) = &self.memory else { return String::new() };
        let hits = mem.recall(text, 5, None).unwrap_or_default();
        if hits.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = hits
            .iter()
            .filter(|m| m.layer != loki_memory::Layer::Episodic)
            .map(|m| format!("- [{}] {}", if m.origin == loki_memory::Origin::Inferred { "guess, unconfirmed" } else { "user said" }, m.text))
            .collect();
        if lines.is_empty() {
            return String::new();
        }
        format!("\nWhat the user has told you (use only if relevant; if it changes what you do, say so in \"say\"):\n{}", lines.join("\n"))
    }

    async fn ask_planner(&self, text: &str, failures: Option<&str>) -> Result<Planned> {
        let provider = loki_llm::from_config(&self.llm, self.provider.as_deref())?;
        self.llm_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut user = format!("Request: {text}{}", self.memory_context(text));
        if let Some(f) = failures {
            user.push_str(&format!("\nThe previous attempt failed:\n{f}\nPropose a corrected plan, or say why it can't be done."));
        }
        let mut stream = provider.stream(ChatRequest { system: Some(self.system_prompt()), messages: vec![Message::user(user)] }).await?;
        let mut out = String::new();
        while let Some(d) = stream.next().await {
            match d? {
                Delta::Text(t) => out.push_str(&t),
                Delta::Done { .. } => break,
                Delta::Started { .. } => {}
            }
        }
        self.parse_plan(text, &out)
    }

    /// Parse and validate the planner's JSON. Unknown capabilities or bad
    /// arguments reject the whole plan.
    pub fn parse_plan(&self, text: &str, raw: &str) -> Result<Planned> {
        let start = raw.find('{').ok_or_else(|| anyhow!("planner gave no JSON"))?;
        let end = raw.rfind('}').ok_or_else(|| anyhow!("planner gave no JSON"))?;
        let v: Value = serde_json::from_str(&raw[start..=end]).context("planner JSON")?;
        let say = v.get("say").and_then(Value::as_str).map(str::to_string).filter(|s| !s.trim().is_empty());
        let Some(arr) = v.get("steps").and_then(Value::as_array).filter(|a| !a.is_empty()) else {
            return Ok(Planned::Reply(say.ok_or_else(|| anyhow!("planner said nothing"))?));
        };
        let mut steps = Vec::new();
        for (i, s) in arr.iter().enumerate() {
            let cap = s.get("capability").and_then(Value::as_str).ok_or_else(|| anyhow!("step {i} has no capability"))?;
            let args = s.get("args").cloned().unwrap_or(json!({}));
            let c = self.reg.get(cap).ok_or_else(|| anyhow!("planner used unknown capability '{cap}'"))?;
            c.spec().validate(&args).map_err(|e| anyhow!("step {i} ({cap}): {e}"))?;
            let deps = if i == 0 { vec![] } else { vec![i - 1] };
            steps.push(StepSpec::new(cap, args).after(&deps));
        }
        let title = v.get("title").and_then(Value::as_str).unwrap_or(text).to_string();
        Ok(Planned::Steps { title, steps, source: Source::Llm, say_first: say })
    }
}

fn short(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n { t + "…" } else { t }
}

fn arg(s: &Step, k: &str) -> String {
    s.args.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// What a step did, as a short phrase.
fn phrase(s: &Step) -> String {
    match s.capability.as_str() {
        "app.open" => format!("launched {}", title_case(&arg(s, "app"))),
        "window.focus" => format!("switched to {}", arg(s, "title")),
        "keyboard.type" => "typed it".into(),
        "keyboard.press" => format!("pressed {}", arg(s, "keys")),
        "ui.click" => format!("clicked {}", arg(s, "name")),
        "window.close" => format!("closed {}", arg(s, "title")),
        "screen.read" | "screen.ocr" => "read the screen".into(),
        other => other.replace('.', " "),
    }
}

fn title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn join_and(parts: &[String]) -> String {
    match parts.len() {
        0 => String::new(),
        1 => parts[0].clone(),
        n => format!("{} and {}", parts[..n - 1].join(", "), parts[n - 1]),
    }
}

/// What the screen says, short enough to speak.
fn spoken_read(summary: &str) -> String {
    let full = summary.lines().next().unwrap_or("").trim_start_matches("Window: ").trim().trim_start_matches('*');
    // "My note - Notepad" → "Notepad": the app name reads better aloud.
    let title = full.rsplit(" - ").next().unwrap_or(full).trim().to_string();
    if let Some(text) = summary.lines().find_map(|l| l.strip_prefix("Text: ")) {
        let body: String = summary.split("Text: ").nth(1).unwrap_or(text).lines().take_while(|l| !l.starts_with("- ")).collect::<Vec<_>>().join(" ");
        return format!("{title} says: {}", short(body.trim(), 200));
    }
    let items: Vec<&str> = summary.lines().skip(1).filter_map(|l| l.strip_prefix("- ")).filter_map(|l| l.split_once(": ").map(|(_, n)| n)).take(6).collect();
    if items.is_empty() {
        format!("{title} is in front, and I can't read anything else there.")
    } else {
        format!("{title} is in front. I can see {}.", join_and(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>()))
    }
}

/// The judge: one honest sentence (or two) about what happened.
pub fn report(steps: &[Step]) -> String {
    let mut done = Vec::new();
    let mut unconfirmed = Vec::new();
    let mut problems = Vec::new();
    let mut declined = Vec::new();
    let mut reads = Vec::new();
    for s in steps {
        let summary = s.result_summary.clone().unwrap_or_default();
        match (s.status, s.result_state) {
            (StepStatus::Succeeded, Some(ResultState::Verified)) if s.capability.starts_with("screen.") => reads.push(spoken_read(&summary)),
            // Memory and skill results are already written to be spoken.
            (StepStatus::Succeeded, _) if s.capability.starts_with("memory.") || s.capability.starts_with("skill.") => reads.push(summary.clone()),
            (StepStatus::Succeeded, Some(ResultState::Verified)) | (StepStatus::Succeeded, Some(ResultState::HandedOff)) => done.push(phrase(s)),
            (StepStatus::Succeeded, _) => unconfirmed.push(phrase(s)),
            (StepStatus::Cancelled, _) => declined.push(phrase(s).replacen("launched", "launch", 1).replacen("closed", "close", 1).replacen("typed it", "type it", 1).replacen("pressed", "press", 1).replacen("clicked", "click", 1)),
            (StepStatus::Skipped, _) => {}
            (StepStatus::OutcomeUnknown, _) => problems.push(format!("I'm not sure it {}", phrase(s))),
            (StepStatus::Failed, _) => problems.push(if summary.is_empty() { format!("couldn't {}", phrase(s)) } else { summary.clone() }),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if !done.is_empty() {
        let all_good = unconfirmed.is_empty() && problems.is_empty() && declined.is_empty();
        let mut s = format!("{}{}.", if all_good { "Done. I " } else { "I " }, join_and(&done));
        if all_good && steps.iter().any(|s| s.capability == "keyboard.type") {
            s.push_str(" Checked, it's there.");
        }
        out.push(s);
    }
    if !unconfirmed.is_empty() {
        out.push(format!("I {}, but I couldn't confirm it.", join_and(&unconfirmed)));
    }
    if !declined.is_empty() {
        out.push(format!("I didn't {}, as you said.", join_and(&declined)));
    }
    out.extend(reads);
    if !problems.is_empty() {
        let p = problems.iter().map(|p| { let mut c = p.chars(); c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default() }).collect::<Vec<_>>();
        out.push(format!("{}.", p.join(". ").trim_end_matches('.')));
    }
    if out.is_empty() {
        "Nothing to do.".into()
    } else {
        out.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(cap: &str, args: Value, status: StepStatus, state: Option<ResultState>, summary: &str) -> Step {
        Step {
            id: "s".into(),
            task_id: "t".into(),
            seq: 0,
            capability: cap.into(),
            args,
            args_hash: String::new(),
            status,
            idempotency_key: String::new(),
            attempts: 1,
            result_state: state,
            result_summary: Some(summary.into()),
            depends_on: vec![],
        }
    }

    fn brain() -> Brain {
        let mut reg = Registry::new();
        loki_hands::register_all(&mut reg).unwrap();
        Brain::new(Arc::new(reg), LlmConfig::default(), Some("fake".into()))
    }

    #[test]
    fn honest_reports() {
        use ResultState::*;
        use StepStatus::*;
        let ok = report(&[
            step("app.open", json!({"app":"notepad"}), Succeeded, Some(Verified), ""),
            step("keyboard.type", json!({"text":"hi"}), Succeeded, Some(Verified), ""),
        ]);
        assert_eq!(ok, "Done. I launched Notepad and typed it. Checked, it's there.");

        let mixed = report(&[
            step("app.open", json!({"app":"notepad"}), Succeeded, Some(Verified), ""),
            step("keyboard.press", json!({"keys":"ctrl+s"}), Succeeded, Some(SubmittedUnverified), ""),
            step("window.close", json!({"title":"Notepad"}), Cancelled, None, "you declined"),
        ]);
        assert_eq!(mixed, "I launched Notepad. I pressed ctrl+s, but I couldn't confirm it. I didn't close Notepad, as you said.");

        let bad = report(&[step("app.open", json!({"app":"zork"}), StepStatus::Failed, Some(ResultState::Failed), "I don't know an app called 'zork' yet")]);
        assert_eq!(bad, "I don't know an app called 'zork' yet.");
    }

    #[test]
    fn reads_are_spoken_briefly() {
        let r = report(&[step(
            "screen.read",
            json!({}),
            StepStatus::Succeeded,
            Some(ResultState::Verified),
            "Window: Untitled - Notepad\nText: Buy milk\nand eggs\n- document: Text editor",
        )]);
        assert_eq!(r, "Notepad says: Buy milk and eggs");
    }

    #[test]
    fn planner_output_is_validated_against_the_registry() {
        let b = brain();
        let good = b.parse_plan("x", r#"Sure: {"title":"t","steps":[{"capability":"app.open","args":{"app":"notepad"}}]}"#).unwrap();
        assert!(matches!(good, Planned::Steps { ref steps, source: Source::Llm, .. } if steps.len() == 1));
        assert!(b.parse_plan("x", r#"{"steps":[{"capability":"shell.run","args":{"cmd":"format c:"}}]}"#).is_err(), "unknown capability");
        assert!(b.parse_plan("x", r#"{"steps":[{"capability":"app.open","args":{"app":"notepad","sneaky":1}}]}"#).is_err(), "unknown arg");
        assert!(matches!(b.parse_plan("x", r#"{"say":"It's sunny."}"#).unwrap(), Planned::Reply(s) if s == "It's sunny."));
    }

    #[test]
    fn teaching_commands() {
        assert_eq!(parse_learn("Hey Loki, learn a skill called standup note"), Some(Learn::Start("standup note".into())));
        assert_eq!(parse_learn("learn this as morning setup"), Some(Learn::Start("morning setup".into())));
        assert_eq!(parse_learn("save the skill"), Some(Learn::Save));
        assert_eq!(parse_learn("done learning"), Some(Learn::Save));
        assert_eq!(parse_learn("cancel learning"), Some(Learn::Cancel));
        assert_eq!(parse_learn("open notepad"), None);
    }

    #[tokio::test]
    async fn skills_replay_with_zero_llm_calls_and_memory_answers_who() {
        let skills = Arc::new(SkillStore::open_in_memory().unwrap());
        skills
            .save("standup note", &[StepSpec::new("app.open", json!({"app": "notepad"})), StepSpec::new("keyboard.type", json!({"text": "Standup", "window": "Notepad"}))])
            .unwrap();
        let mem = Arc::new(MemoryStore::open_in_memory().unwrap());
        mem.remember("Ravi is my manager", loki_memory::Origin::Said, None).unwrap();
        let b = brain().with_skills(skills).with_memory(mem);

        match b.plan("Hey Loki, run standup note with Demo at 5").await {
            Planned::Steps { source: Source::Skill(n), steps, .. } => {
                assert_eq!(n, "standup note");
                assert_eq!(steps[1].args["text"], "Demo at 5");
            }
            other => panic!("expected skill, got {other:?}"),
        }
        match b.plan("who is Ravi").await {
            Planned::Steps { steps, .. } => assert_eq!(steps[0].capability, "memory.recall"),
            other => panic!("expected recall, got {other:?}"),
        }
        assert_eq!(b.llm_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no LLM involved");
        // Someone it doesn't know goes to the planner.
        let _ = b.plan("who is the president of france").await;
        assert_eq!(b.llm_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn grammar_first_then_planner() {
        let b = brain();
        assert!(matches!(b.plan("open notepad and type hi").await, Planned::Steps { source: Source::Grammar, .. }));
        // The fake provider returns non-JSON, so an open-ended request is a reply, not an action.
        assert!(matches!(b.plan("what's the capital of france").await, Planned::Reply(_)));
    }
}
