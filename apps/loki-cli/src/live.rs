//! `loki run`: the whole assistant in one process.
//!
//!   ears ─┐                       ┌─ hands (Windows capabilities)
//!         ├─ brain ─ workflow ────┤
//!   orb ──┘   (grammar / LLM)     └─ approvals: orb button or spoken "yes"
//!   mouth ◄── judge (honest report)
//!
//! Speak ("Hey Loki, open Notepad and type hello") or type in the orb.
//! Stop button, Esc or "Hey Loki, stop" cancels whatever is running.

use crate::voice;
use anyhow::Result;
use async_trait::async_trait;
use loki_brain::{Brain, Learn, Planned, Source};
use loki_memory::MemoryStore;
use loki_skills::SkillStore;
use loki_core::Config;
use loki_ears::{EarCmd, EarEvent, Ears, EarsConfig, Models};
use loki_kernel::{parse_answer, Answer, ApprovalRequest};
use loki_mouth::{Mouth, Speech, Tone};
use loki_orb::{ClientMsg, Orb};
use loki_overlay::Overlay;
use loki_registry::{Registry, ResultState, Risk};
use loki_trace::{Recorder, Stage};
use loki_workflow::{Approver, Engine, Step, StepStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(clap::Args)]
pub struct RunArgs {
    /// No microphone: type commands in the orb instead.
    #[arg(long)]
    no_mic: bool,
    /// Don't speak (captions only).
    #[arg(long)]
    mute: bool,
    /// Also open the orb panel: approval buttons, task list, command box.
    #[arg(long)]
    panel: bool,
    /// No floating orb overlay.
    #[arg(long)]
    no_overlay: bool,
    /// Port for the orb server.
    #[arg(long, default_value_t = 7878)]
    port: u16,
    /// LLM provider override: claude_cli, openrouter or fake.
    #[arg(short, long)]
    provider: Option<String>,
    /// Commands to run at start, one per flag, as if you had typed them.
    #[arg(long)]
    script: Vec<String>,
}

/// Everything that shows Loki's state: the desktop overlay orb, plus the
/// orb panel page (approval buttons, task list, command box) when open.
#[derive(Clone)]
struct Ui {
    orb: Orb,
    overlay: Option<Overlay>,
}

impl Ui {
    fn state(&self, state: &str, text: Option<&str>) {
        self.orb.state(state, text);
        if let Some(o) = &self.overlay {
            o.state(state, text);
        }
    }
    fn caption(&self, text: &str) {
        self.orb.caption(text);
        if let Some(o) = &self.overlay {
            o.caption(text);
        }
    }
    fn level(&self, v: Option<f32>) {
        self.orb.level(v);
        if let Some(o) = &self.overlay {
            o.level(v);
        }
    }
    fn task(&self, title: &str, steps: Value, done: bool) {
        self.orb.task(title, steps, done);
    }
    fn approval(&self, nonce: &str, preview: &str, risk: &str, secs: u64) {
        self.orb.approval(nonce, preview, risk, secs);
    }
    fn approval_done(&self, nonce: &str, yes: bool) {
        self.orb.approval_done(nonce, yes);
    }
    fn clients(&self) -> usize {
        self.orb.clients()
    }
}

enum Input {
    Command { text: String, source: &'static str },
    Stop,
    Approve { nonce: String, yes: bool },
}

struct Live {
    orb: Ui,
    mouth: Option<Arc<Mouth>>,
    ear_cmd: Option<std::sync::mpsc::Sender<EarCmd>>,
    /// When set, the next thing heard goes here (a yes/no) instead of the brain.
    answer_slot: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    speaking: Mutex<Option<Speech>>,
    reg: Arc<Registry>,
    engine: Arc<Engine>,
    brain: Brain,
    cfg: Config,
    busy: AtomicBool,
    running: Mutex<Option<String>>,
    memory: Arc<MemoryStore>,
    skills: Arc<SkillStore>,
    /// Teaching a skill: its name and the steps done so far.
    learning: Mutex<Option<(String, Vec<loki_workflow::StepSpec>)>>,
}

impl Live {
    fn say(&self, text: &str, tone: Tone) -> Option<Speech> {
        eprintln!("loki « {text}");
        self.orb.state("speaking", Some(text));
        let Some(m) = &self.mouth else {
            self.orb.state("idle", None);
            return None;
        };
        let s = m.say_tone(text, tone);
        *self.speaking.lock().unwrap() = Some(s.clone());
        Some(s)
    }

    /// Speak and return when finished (or stopped).
    async fn say_wait(&self, text: &str, tone: Tone) {
        if let Some(s) = self.say(text, tone) {
            let _ = tokio::task::spawn_blocking(move || s.wait()).await;
        }
    }

    fn hush(&self) {
        if let Some(s) = self.speaking.lock().unwrap().take() {
            s.stop();
        }
    }

    fn stop_all(&self) {
        self.hush();
        for (nonce, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(false);
            self.orb.approval_done(&nonce, false);
        }
        if let Some(tid) = self.running.lock().unwrap().clone() {
            if let Ok(rec) = voice::recorder(&self.cfg) {
                let _ = self.engine.cancel(&tid, &rec);
            }
        }
    }

    fn label(&self, s: &Step) -> String {
        let a = |k: &str| s.args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let mut l = match s.capability.as_str() {
            "app.open" => format!("Open {}", a("app")),
            "keyboard.type" => {
                let t = a("text").replace('\n', " ⏎ ");
                let t: String = if t.chars().count() > 42 { t.chars().take(40).collect::<String>() + "…" } else { t };
                format!("Type “{t}”")
            }
            "keyboard.press" => format!("Press {}", a("keys")),
            "ui.click" => format!("Click “{}”", a("name")),
            "window.focus" => format!("Switch to {}", a("title")),
            "window.close" => format!("Close {}", a("title")),
            "screen.read" | "screen.ocr" => {
                let w = a("window");
                if w.is_empty() { "Read the screen".into() } else { format!("Read {w}") }
            }
            "memory.remember" => format!("Remember “{}”", a("text")),
            "memory.recall" => {
                let t = a("topic");
                if a("layer") == "episodic" { "Look back at what I did".into() } else if t.is_empty() { "Recall what you told me".into() } else { format!("Recall {t}") }
            }
            "memory.forget" => format!("Forget {}", a("topic")),
            "skill.list" => "List your skills".into(),
            "skill.delete" => format!("Delete the {} skill", a("name")),
            other => other.to_string(),
        };
        if self.reg.get(&s.capability).is_some_and(|c| matches!(c.spec().risk, Risk::R3 | Risk::R4)) && s.status.is_open() {
            l.push_str("  · needs your OK");
        }
        l
    }

    fn publish(&self, title: &str, steps: &[Step], done: bool) {
        let rows: Vec<Value> = steps
            .iter()
            .map(|s| {
                let st = match (s.status, s.result_state) {
                    (StepStatus::Running, _) => "running",
                    (StepStatus::AwaitingApproval, _) => "waiting",
                    (StepStatus::Succeeded, Some(ResultState::Verified | ResultState::HandedOff)) => "done",
                    (StepStatus::Succeeded, _) => "unverified",
                    (StepStatus::Failed | StepStatus::OutcomeUnknown, _) => "failed",
                    (StepStatus::Skipped | StepStatus::Cancelled, _) => "skipped",
                    _ => "pending",
                };
                json!({ "label": self.label(s), "status": st })
            })
            .collect();
        self.orb.task(title, json!(rows), done);
    }
}

/// Approvals: the orb shows Yes/No, Loki asks out loud and listens.
/// Whichever answer comes first wins; silence means no.
struct LiveApprover(Arc<Live>);

#[async_trait]
impl Approver for LiveApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Answer {
        let live = &self.0;
        let secs = (req.expires_ms.saturating_sub(req.created_ms) / 1000).clamp(10, 120);
        let (ui_tx, ui_rx) = oneshot::channel();
        live.pending.lock().unwrap().insert(req.nonce.clone(), ui_tx);
        live.orb.approval(&req.nonce, &req.preview, &req.risk.to_string(), secs);
        let what = live
            .engine
            .steps(&req.task_id)
            .ok()
            .and_then(|v| v.into_iter().find(|s| s.id == req.step_id))
            .map(|s| live.label(&s).replace("  · needs your OK", "").to_lowercase())
            .unwrap_or_else(|| voice::speakable(&req.preview));
        live.orb.state("confirm", Some(&format!("OK to {what}? Say yes or no")));
        eprintln!("\n⚠  needs your OK [{}]: {}", req.risk, req.preview);

        let race = async {
            let mut ui_rx = ui_rx;
            let mut line = format!("I need your OK to {what}.");
            if req.readback {
                line.push_str(" This may not be reversible.");
            }
            line.push_str(" Say yes, or tap Yes.");
            // Asking out loud; a tap while it talks still counts.
            tokio::select! {
                a = &mut ui_rx => return a.map(|y| if y { Answer::Yes } else { Answer::No }).unwrap_or(Answer::No),
                _ = live.say_wait(&line, Tone::Hard) => {}
            }
            live.orb.state("confirm", Some(&format!("OK to {what}? Say yes or no")));
            let (v_tx, v_rx) = oneshot::channel::<String>();
            if let Some(cmd) = &live.ear_cmd {
                *live.answer_slot.lock().unwrap() = Some(v_tx);
                let _ = cmd.send(EarCmd::ListenNow { timeout_ms: 7000 });
            }
            tokio::select! {
                a = ui_rx => a.map(|y| if y { Answer::Yes } else { Answer::No }).unwrap_or(Answer::No),
                Ok(t) = v_rx => {
                    let a = parse_answer(&t);
                    eprintln!("   heard \"{t}\" → {a:?}");
                    a
                }
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(secs), race).await.unwrap_or(Answer::Timeout);
        live.answer_slot.lock().unwrap().take();
        live.pending.lock().unwrap().remove(&req.nonce);
        live.orb.approval_done(&req.nonce, answer == Answer::Yes);
        eprintln!("   → {answer:?}");
        live.orb.state("acting", None);
        answer
    }
}

async fn handle(live: Arc<Live>, text: String, source: &'static str) {
    eprintln!("you  » {text}");
    let rec = voice::recorder(&live.cfg).unwrap_or_else(|_| Recorder::disabled());
    rec.emit(Stage::Input, "request_received", json!({ "modality": source, "content": rec.content(&text) }));
    if let Some(a) = voice::instant_answer(&text) {
        if a.is_empty() {
            live.stop_all();
            live.orb.state("idle", Some("Stopped."));
        } else {
            live.say(&a, Tone::Hard);
        }
        return;
    }
    live.orb.state("thinking", Some(&format!("“{text}”")));
    let plan = live.brain.plan(&text).await;
    let (title, steps, src, say_first) = match plan {
        Planned::Reply(r) => {
            live.say(&r, Tone::Soft);
            return;
        }
        Planned::Learn(l) => {
            teach(&live, l);
            return;
        }
        Planned::Steps { title, steps, source, say_first } => (title, steps, source, say_first),
    };
    if let Some(s) = say_first {
        live.say(&s, Tone::Hard);
    }
    if let Source::Skill(name) = &src {
        eprintln!("   skill “{name}”: replaying {} steps, no LLM", steps.len());
        let _ = live.skills.record_use(name);
        live.orb.caption(&format!("Running your skill: {name}"));
    }
    let mut report = run_plan(&live, &title, steps, source, &rec).await;
    if let Some((tid, r)) = report.clone() {
        let steps = live.engine.steps(&tid).unwrap_or_default();
        let failed = steps.iter().any(|s| matches!(s.status, StepStatus::Failed | StepStatus::OutcomeUnknown));
        if failed && src == Source::Llm {
            if let Some(Planned::Steps { title, steps, .. }) = live.brain.repair(&text, &steps).await {
                live.say("That didn't work. Trying another way.", Tone::Soft);
                report = run_plan(&live, &title, steps, source, &rec).await.or(Some((tid, r)));
            }
        }
    }
    match report {
        Some((tid, r)) => {
            let steps = live.engine.steps(&tid).unwrap_or_default();
            let acted = steps.iter().any(|s| loki_skills::keep_step(&s.capability));
            if acted {
                // Episodic memory: what Loki did, kept 30 days.
                let outcome = if steps.iter().all(|s| s.status == StepStatus::Succeeded) { "done" } else { "not fully done" };
                let _ = live.memory.log_episode(&format!("{title} ({outcome})"));
                // Teaching: keep the steps that worked.
                if let Some((_, taught)) = live.learning.lock().unwrap().as_mut() {
                    for s in steps.iter().filter(|s| s.status == StepStatus::Succeeded && loki_skills::keep_step(&s.capability)) {
                        taught.push(loki_workflow::StepSpec::new(&s.capability, s.args.clone()));
                    }
                }
            }
            let tone = if r.starts_with("Done") { Tone::Hard } else { Tone::Soft };
            live.say(&r, tone);
        }
        None => {
            live.orb.state("error", Some("Something went wrong inside me."));
        }
    }
}

/// Start, save or cancel teaching a skill.
fn teach(live: &Arc<Live>, cmd: Learn) {
    let mut learning = live.learning.lock().unwrap();
    let line = match cmd {
        Learn::Start(name) => {
            let name = loki_skills::clean_name(&name);
            *learning = Some((name.clone(), vec![]));
            format!("Okay, I'm watching. Do the steps, then say save the skill. This one is called {name}.")
        }
        Learn::Save => match learning.take() {
            None => "I'm not learning anything right now. Say: learn a skill called, and a name.".into(),
            Some((name, steps)) => match live.skills.save(&name, &steps) {
                Ok(sk) => {
                    let slot = if sk.slot().is_some() { format!(" Say {name} with, and some text, to type something else.") } else { String::new() };
                    format!("Saved {name}, {} steps. Say {name} to run it.{slot}", sk.steps.len())
                }
                Err(e) => {
                    *learning = Some((name, steps));
                    format!("I couldn't save it: {e}.")
                }
            },
        },
        Learn::Cancel => match learning.take() {
            Some((name, _)) => format!("Okay, forgot the {name} skill I was learning."),
            None => "I wasn't learning anything.".into(),
        },
    };
    drop(learning);
    live.say(&line, Tone::Hard);
}

/// Create + run a task, streaming progress to the orb. Returns (task id, spoken report).
async fn run_plan(live: &Arc<Live>, title: &str, steps: Vec<loki_workflow::StepSpec>, source: &str, rec: &Recorder) -> Option<(String, String)> {
    let tid = match live.engine.create_task(source, title, steps, None, rec) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("plan rejected: {e:#}");
            live.say(&format!("I can't do that safely: {e}"), Tone::Soft);
            return None;
        }
    };
    *live.running.lock().unwrap() = Some(tid.clone());
    live.orb.state("acting", None);
    let ticker = {
        let (live, tid, title) = (live.clone(), tid.clone(), title.to_string());
        tokio::spawn(async move {
            loop {
                if let Ok(s) = live.engine.steps(&tid) {
                    live.publish(&title, &s, false);
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
    };
    let approver = LiveApprover(live.clone());
    let status = live.engine.run(&tid, &approver, rec).await;
    ticker.abort();
    *live.running.lock().unwrap() = None;
    let steps = live.engine.steps(&tid).unwrap_or_default();
    live.publish(title, &steps, true);
    for s in &steps {
        eprintln!("   {:<14} {:<12} {}", s.capability, s.status.as_str(), s.result_summary.clone().unwrap_or_default().lines().next().unwrap_or(""));
    }
    match status {
        Ok(st) => {
            eprintln!("   task → {st}");
            let declined = steps.iter().any(|s| s.result_summary.as_deref().is_some_and(|m| m.contains("declined") || m.contains("timed out") || m.contains("no answer")));
            if st == loki_workflow::TaskStatus::Cancelled && !declined && steps.iter().all(|s| s.status != StepStatus::Failed) {
                return Some((tid, "Stopped.".into()));
            }
            Some((tid, loki_brain::report(&steps)))
        }
        Err(e) => {
            eprintln!("   task error: {e:#}");
            Some((tid, format!("Something broke: {}", e.to_string().chars().take(120).collect::<String>())))
        }
    }
}

fn open_window(url: &str) {
    let (sw, _) = loki_hands::win::screen_size();
    let (w, h) = (460, 520);
    let x = (sw - w - 24).max(0); // top right, clear of the overlay orb
    let profile = loki_core::loki_home().join("orb-profile");
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", "msedge"])
        .arg(format!("--app={url}"))
        .arg(format!("--window-size={w},{h}"))
        .arg(format!("--window-position={x},24"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .spawn();
}

pub async fn run(args: RunArgs) -> Result<ExitCode> {
    let cfg = Config::load()?;
    let (server, mut inbox) = Orb::start(args.port).await?;
    eprintln!("panel    {}", server.url);
    if args.panel {
        open_window(&server.url);
    }
    let overlay = if args.no_overlay { None } else { Some(Overlay::start(Default::default())?) };
    let orb = Ui { orb: server, overlay };
    orb.state("thinking", Some("Waking up…"));

    let mouth = if args.mute {
        None
    } else {
        let m = tokio::task::spawn_blocking(|| voice::mouth(None)).await??;
        eprintln!("speaker  {} ({})", m.device, m.voice_name());
        Some(Arc::new(m))
    };

    let memory = Arc::new(MemoryStore::open(&loki_core::loki_home().join("memory.db"), Some(Config::trace_dir()))?);
    let skills = Arc::new(SkillStore::open(&loki_core::loki_home().join("skills.db"))?);
    let mut reg = Registry::new();
    loki_hands::register_all(&mut reg)?;
    loki_memory::caps::register_all(&mut reg, memory.clone())?;
    loki_skills::register_all(&mut reg, skills.clone())?;
    let reg = Arc::new(reg);
    let engine = Arc::new(Engine::open(&loki_core::loki_home().join("loki.db"), reg.clone())?);
    let brain = Brain::new(reg.clone(), cfg.llm.clone(), args.provider.clone()).with_memory(memory.clone()).with_skills(skills.clone());

    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Input>();
    let answer_slot: Arc<Mutex<Option<oneshot::Sender<String>>>> = Default::default();

    // Ears on their own thread; events become inputs.
    let mut ear_cmd = None;
    if !args.no_mic {
        let ears = Ears::start_mic(EarsConfig::new(Models::default()))?;
        eprintln!("mic      {}  ·  say \"Hey Loki\"", voice::wait_ready(&ears)?);
        ear_cmd = Some(ears.commander());
        let (tx, orb, slot) = (in_tx.clone(), orb.clone(), answer_slot.clone());
        std::thread::spawn(move || {
            let mut listening = false;
            for ev in ears.events.iter() {
                match ev {
                    EarEvent::Wake { .. } => {
                        listening = true;
                        orb.state("listening", None);
                        let _ = tx.send(Input::Command { text: "\u{1}wake".into(), source: "voice" });
                    }
                    EarEvent::Listening => {
                        listening = true;
                        orb.state("listening", None);
                    }
                    EarEvent::Partial(t) => orb.caption(&t),
                    EarEvent::Level(v) if listening => orb.level(Some(v)),
                    EarEvent::NoSpeech => {
                        listening = false;
                        orb.level(None);
                        if slot.lock().unwrap().is_none() {
                            orb.state("idle", None);
                        }
                    }
                    EarEvent::Final { text, .. } => {
                        listening = false;
                        orb.level(None);
                        if let Some(s) = slot.lock().unwrap().take() {
                            let _ = s.send(text);
                        } else if !text.trim().is_empty() {
                            let _ = tx.send(Input::Command { text, source: "voice" });
                        }
                    }
                    EarEvent::Ended => break,
                    _ => {}
                }
            }
            drop(ears);
        });
    }

    // Orb messages become inputs.
    {
        let tx = in_tx.clone();
        tokio::spawn(async move {
            while let Some(m) = inbox.recv().await {
                let _ = tx.send(match m {
                    ClientMsg::Say(text) => Input::Command { text, source: "orb" },
                    ClientMsg::Stop => Input::Stop,
                    ClientMsg::Approve { nonce, yes } => Input::Approve { nonce, yes },
                });
            }
        });
    }

    let live = Arc::new(Live {
        orb: orb.clone(),
        mouth,
        ear_cmd,
        answer_slot,
        pending: Default::default(),
        speaking: Default::default(),
        reg,
        engine,
        brain,
        cfg,
        busy: AtomicBool::new(false),
        running: Default::default(),
        memory,
        skills,
        learning: Default::default(),
    });

    orb.state("idle", None);
    live.say("Loki online.", Tone::Hard);

    // Scripted commands (demos): wait for the orb page, then run in order.
    if !args.script.is_empty() {
        let (tx, orb, live2) = (in_tx.clone(), orb.clone(), live.clone());
        let script = args.script.clone();
        let wait_for_panel = args.panel;
        tokio::spawn(async move {
            for _ in 0..if wait_for_panel { 100 } else { 0 } {
                if orb.clients() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            for cmd in script {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                while live2.busy.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let speech = live2.speaking.lock().unwrap().clone();
                if let Some(s) = speech {
                    let _ = tokio::task::spawn_blocking(move || s.wait()).await;
                }
                let _ = tx.send(Input::Command { text: cmd, source: "orb" });
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
    }

    eprintln!("ready    type in the orb, or say \"Hey Loki\" · Ctrl+C quits");
    loop {
        let input = tokio::select! {
            i = in_rx.recv() => match i { Some(i) => i, None => break },
            _ = tokio::signal::ctrl_c() => break,
        };
        match input {
            Input::Stop => {
                eprintln!("■ stop");
                live.stop_all();
                live.orb.state("idle", Some("Stopped."));
            }
            Input::Approve { nonce, yes } => {
                if let Some(tx) = live.pending.lock().unwrap().remove(&nonce) {
                    let _ = tx.send(yes);
                }
            }
            Input::Command { text, source } => {
                if text == "\u{1}wake" {
                    live.hush(); // barge-in
                    continue;
                }
                if voice::instant_answer(&text).is_some_and(|a| a.is_empty()) {
                    live.stop_all();
                    live.orb.state("idle", Some("Stopped."));
                    continue;
                }
                if live.busy.swap(true, Ordering::SeqCst) {
                    live.say("Still on the last one. Say stop to cancel it.", Tone::Soft);
                    continue;
                }
                live.hush();
                let l = live.clone();
                tokio::spawn(async move {
                    handle(l.clone(), text, source).await;
                    l.busy.store(false, Ordering::SeqCst);
                });
            }
        }
    }
    live.stop_all();
    if let Some(o) = &live.orb.overlay {
        o.close();
    }
    eprintln!("bye");
    Ok(ExitCode::SUCCESS)
}
