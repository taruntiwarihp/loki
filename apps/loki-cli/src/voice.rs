//! `loki voice …`: ears + mouth + the fast local lane + spoken approvals.
//!
//!   loki voice doctor            models, microphone, speaker
//!   loki voice say "text"        speak (--tone hard|soft, --voice bm_george)
//!   loki voice listen            wake word + live transcript, no replies
//!   loki voice run               the full loop: "Hey Loki, …" → answer
//!   loki voice bench             end-to-end latency, no microphone needed
//!   loki voice approve           Phase 1 demo, approved by voice

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use clap::Subcommand;
use futures::StreamExt;
use loki_core::Config;
use loki_ears::{EarCmd, EarEvent, Ears, EarsConfig, Models};
use loki_kernel::{parse_answer, Answer, ApprovalRequest};
use loki_llm::{ChatRequest, Delta, Message};
use loki_mouth::{Mouth, MouthConfig, Tone};
use loki_trace::{Recorder, Stage};
use loki_workflow::Approver;
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Subcommand)]
pub enum VoiceCmd {
    /// Check models, microphone and speaker.
    Doctor,
    /// Speak a line.
    Say {
        #[arg(long, default_value = "hard")]
        tone: String,
        /// Kokoro voice, e.g. bm_george (default), bm_fable, am_onyx, am_fenrir, bm_daniel.
        #[arg(long)]
        voice: Option<String>,
        /// Say it this many times (warm timings after the first).
        #[arg(long, default_value_t = 1)]
        repeat: usize,
        /// TTS threads.
        #[arg(long)]
        threads: Option<i32>,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Wake word + live transcript only (no answers).
    Listen,
    /// "Hey Loki, …" → instant answer or LLM → spoken reply. Ctrl+C to quit.
    Run {
        /// Provider override for non-instant questions: claude_cli, openrouter, fake.
        #[arg(short, long)]
        provider: Option<String>,
    },
    /// Measure "Hey Loki, what time is it?" end to end, using a synthetic speaker.
    Bench {
        #[arg(long, default_value = "Hey Loki. What time is it?")]
        say: String,
        #[arg(long, default_value_t = 3)]
        runs: usize,
        /// Use this recording as the question instead of rendering one.
        #[arg(long)]
        wav: Option<String>,
    },
    /// Run the Phase 1 demo task; approvals are asked and answered by voice.
    Approve,
}

pub async fn run(cmd: VoiceCmd) -> Result<ExitCode> {
    match cmd {
        VoiceCmd::Doctor => doctor(),
        VoiceCmd::Say { tone, voice, repeat, threads, text } => {
            let tone = Tone::parse(&tone).ok_or_else(|| anyhow!("tone must be hard or soft"))?;
            let mouth = mouth_with(voice.as_deref(), threads)?;
            for _ in 0..repeat.max(1) {
                let t0 = loki_core::now_ms();
                let s = mouth.say_tone(&text.join(" "), tone);
                let first = s.first_audio_ms(Duration::from_secs(10));
                s.wait();
                eprintln!("\x1b[2m[{} · first audio {} ms]\x1b[0m", mouth.voice_name(), first.map(|f| f.saturating_sub(t0)).unwrap_or(0));
            }
            Ok(ExitCode::SUCCESS)
        }
        VoiceCmd::Listen => tokio::task::spawn_blocking(listen).await?,
        VoiceCmd::Run { provider } => {
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || voice_loop(handle, provider)).await?
        }
        VoiceCmd::Bench { say, runs, wav } => tokio::task::spawn_blocking(move || bench(&say, runs, wav)).await?,
        VoiceCmd::Approve => {
            let mouth = Arc::new(mouth(None)?);
            let ears = Arc::new(Mutex::new(Ears::start_mic(EarsConfig::new(Models::default()))?));
            wait_ready(&ears.lock().unwrap())?;
            crate::tasks::demo(&VoiceApprover { mouth, ears }, "voice").await
        }
    }
}

pub(crate) fn mouth(voice: Option<&str>) -> Result<Mouth> {
    mouth_with(voice, None)
}

fn mouth_with(voice: Option<&str>, threads: Option<i32>) -> Result<Mouth> {
    let mut cfg = MouthConfig::default();
    if let Some(t) = threads {
        cfg.num_threads = t;
    }
    if let Some(v) = voice {
        cfg.voice = loki_mouth::voice_id(v).ok_or_else(|| anyhow!("unknown voice {v}; try: {}", loki_mouth::VOICES.join(", ")))?;
    }
    Mouth::new(cfg)
}

fn doctor() -> Result<ExitCode> {
    let models = Models::default();
    let missing = models.missing();
    let kokoro = MouthConfig::default().models_dir.join(loki_mouth::KOKORO_DIR).join("voices.bin");
    println!("models   {}", models.dir.display());
    for m in &missing {
        println!("  missing {m}");
    }
    println!("  kokoro  {}", if kokoro.exists() { "ok" } else { "missing" });
    match models.keyword_line("hey loki", 1.5, 0.2) {
        Ok(k) => println!("wake     {}", k.trim()),
        Err(e) => println!("wake     error: {e:#}"),
    }
    match Ears::start_mic(EarsConfig::new(models)) {
        Ok(e) => match e.events.recv_timeout(Duration::from_secs(5)) {
            Ok(EarEvent::Ready { source }) => println!("mic      {source}"),
            other => println!("mic      not ready: {other:?}"),
        },
        Err(e) => println!("mic      error: {e:#}"),
    }
    match mouth(None) {
        Ok(m) => println!("speaker  {} (voice {})", m.device, m.voice_name()),
        Err(e) => println!("speaker  error: {e:#}"),
    }
    Ok(if missing.is_empty() && kokoro.exists() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

pub(crate) fn wait_ready(ears: &Ears) -> Result<String> {
    match ears.events.recv_timeout(Duration::from_secs(10)) {
        Ok(EarEvent::Ready { source }) => Ok(source),
        other => Err(anyhow!("ears did not start: {other:?}")),
    }
}

fn status(s: &str) {
    eprint!("\r\x1b[2K{s}");
    let _ = std::io::stderr().flush();
}

fn listen() -> Result<ExitCode> {
    let ears = Ears::start_mic(EarsConfig::new(Models::default()))?;
    eprintln!("mic: {}  ·  say \"Hey Loki\"  ·  Ctrl+C to quit", wait_ready(&ears)?);
    for ev in ears.events.iter() {
        match ev {
            EarEvent::Wake { .. } => status("● listening…"),
            EarEvent::Partial(t) => status(&format!("● {t}")),
            EarEvent::Final { text, final_ms, speech_end_ms } => {
                status("");
                eprintln!("» {text}  \x1b[2m(endpoint +{} ms)\x1b[0m", final_ms.saturating_sub(speech_end_ms));
            }
            EarEvent::NoSpeech => status("(nothing heard)\n"),
            _ => {}
        }
    }
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------- fast lane

/// Questions answered locally in microseconds, no LLM.
pub fn instant_answer(text: &str) -> Option<String> {
    instant_answer_at(text, chrono::Local::now())
}

fn instant_answer_at(text: &str, now: chrono::DateTime<chrono::Local>) -> Option<String> {
    let t: String = text.to_lowercase().chars().map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' }).collect();
    let words: Vec<&str> = t.split_whitespace().filter(|w| !matches!(*w, "hey" | "loki" | "please" | "okay" | "ok")).collect();
    let has = |w: &str| words.contains(&w);
    // "what did you do today" is about Loki's day, not the date.
    let about_actions = has("did") || has("do") || has("done") || has("doing") || has("happened");
    let asks = (has("what") || has("what's") || has("whats") || has("tell") || words.len() <= 3) && !about_actions;
    if words.is_empty() {
        return None;
    }
    if has("time") && asks && !has("zone") && !has("in") {
        return Some(format!("It's {}.", now.format("%-I:%M %p")));
    }
    if (has("date") || has("day") || has("today")) && asks && !has("tomorrow") && !has("yesterday") {
        return Some(format!("It's {}.", now.format("%A, %-d %B")));
    }
    if words.len() <= 3 && (has("stop") || has("cancel") || has("nevermind") || (has("never") && has("mind")) || has("quiet")) {
        return Some(String::new()); // say nothing
    }
    if (has("who") && has("you")) || (has("your") && has("name")) {
        return Some("I'm Loki.".into());
    }
    None
}

// ---------------------------------------------------------------- the loop

fn voice_loop(rt: tokio::runtime::Handle, provider: Option<String>) -> Result<ExitCode> {
    let cfg = Config::load()?;
    let mouth = mouth(None)?;
    let ears = Ears::start_mic(EarsConfig::new(Models::default()))?;
    let mic = wait_ready(&ears)?;
    eprintln!("Loki is up.  mic: {mic}  ·  speaker: {}  ·  say \"Hey Loki\"", mouth.device);
    let mut speaking: Option<loki_mouth::Speech> = None;
    loop {
        let ev = match ears.events.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => ev,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if speaking.as_ref().is_some_and(|s| s.is_done()) {
                    speaking = None;
                    status("");
                }
                continue;
            }
            Err(_) => break,
        };
        match ev {
            EarEvent::Wake { .. } => {
                // Barge-in: "Hey Loki" while talking cuts Loki off.
                if let Some(s) = speaking.take() {
                    s.stop();
                }
                status("● listening…");
            }
            EarEvent::Partial(t) => status(&format!("● {t}")),
            EarEvent::NoSpeech => status(""),
            EarEvent::Final { text, speech_end_ms, .. } => {
                status("");
                eprintln!("you  » {text}");
                let rec = recorder(&cfg)?;
                rec.emit(Stage::Input, "request_received", json!({ "modality": "voice", "content": rec.content(&text) }));
                let (reply, lane) = match instant_answer(&text) {
                    Some(a) => (a, "instant"),
                    None => {
                        status("◌ thinking…");
                        let r = rt.block_on(ask_llm(&cfg, provider.as_deref(), &text, &rec));
                        status("");
                        match r {
                            Ok(a) => (a, "llm"),
                            Err(e) => {
                                eprintln!("\x1b[31m{e:#}\x1b[0m");
                                ("I can't reach my brain right now.".into(), "error")
                            }
                        }
                    }
                };
                if reply.is_empty() {
                    continue;
                }
                let tone = if lane == "llm" && reply.len() > 120 { Tone::Soft } else { Tone::Hard };
                let s = mouth.say_tone(&reply, tone);
                let first = s.first_audio_ms(Duration::from_secs(15));
                let lat = first.map(|f| f.saturating_sub(speech_end_ms));
                rec.emit(Stage::Output, "speech_started", json!({ "lane": lane, "latency_ms": lat, "content": rec.content(&reply) }));
                eprintln!("loki « {reply}  \x1b[2m({lane} · {} ms after you stopped)\x1b[0m", lat.unwrap_or(0));
                speaking = Some(s);
            }
            EarEvent::Ended => break,
            _ => {}
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn recorder(cfg: &Config) -> Result<Recorder> {
    if cfg.trace.enabled {
        Recorder::new(&Config::trace_dir(), true, cfg.trace.raw_content)
    } else {
        Ok(Recorder::disabled())
    }
}

async fn ask_llm(cfg: &Config, provider: Option<&str>, text: &str, rec: &Recorder) -> Result<String> {
    let p = loki_llm::from_config(&cfg.llm, provider)?;
    rec.emit(Stage::Model, "provider_selected", json!({ "engine": p.name(), "model": p.model() }));
    let system = format!("{}\nYou are speaking out loud: answer in one or two short sentences, no lists, no markdown.", cfg.llm.system_prompt);
    let mut stream = p.stream(ChatRequest { system: Some(system), messages: vec![Message::user(text)] }).await?;
    let mut out = String::new();
    while let Some(d) = stream.next().await {
        match d? {
            Delta::Text(t) => out.push_str(&t),
            Delta::Done { usage } => {
                rec.emit(Stage::Model, "completed", json!({ "usage": usage }));
                break;
            }
            Delta::Started { .. } => {}
        }
    }
    Ok(out.trim().to_string())
}

// ---------------------------------------------------------------- bench

/// A synthetic voice (am_adam) says the line into the ears in real time;
/// Loki (bm_george) answers on the speaker. Measures every hop.
fn bench(line: &str, runs: usize, wav: Option<String>) -> Result<ExitCode> {
    let mouth = mouth(None)?;
    let wav_s = match wav {
        Some(w) => w,
        None => {
            let w = std::env::temp_dir().join("loki-bench-query.wav").to_string_lossy().to_string();
            mouth.render_to_wav(line, loki_mouth::voice_id("am_adam").unwrap(), &w)?;
            w
        }
    };
    eprintln!("bench: {wav_s} → ears → answer by {} on {}", mouth.voice_name(), mouth.device);
    let mut totals = vec![];
    for i in 1..=runs {
        // Start the "speaker" only once the ears are loaded, so timing is real.
        let (tx, rx) = std::sync::mpsc::channel();
        let ears = Ears::start_source(EarsConfig::new(Models::default()), rx, "bench")?;
        wait_ready(&ears)?;
        let audio = loki_ears::wav_source(&wav_s, 600, 1500, true)?;
        std::thread::spawn(move || audio.iter().try_for_each(|c| tx.send(c)));
        let t0 = Instant::now();
        let mut woke_ms = None;
        let mut result = None;
        for ev in ears.events.iter() {
            match ev {
                EarEvent::Wake { .. } => woke_ms = Some(t0.elapsed().as_millis() as u64),
                EarEvent::Final { text, speech_end_ms, final_ms } => {
                    result = Some((text, speech_end_ms, final_ms));
                    break;
                }
                EarEvent::NoSpeech | EarEvent::Ended => break,
                _ => {}
            }
        }
        let Some((text, speech_end, final_ms)) = result else {
            eprintln!("run {i}: {}", if woke_ms.is_some() { "woke, but heard no question" } else { "wake word NOT detected" });
            totals.push(None);
            continue;
        };
        let a0 = loki_core::now_ms();
        let reply = instant_answer(&text).unwrap_or_else(|| "(no instant answer)".into());
        let a1 = loki_core::now_ms();
        eprintln!("run {i}: heard \"{text}\" → \"{reply}\" · wake @{} ms · endpoint {} ms", woke_ms.unwrap_or(0), final_ms.saturating_sub(speech_end));
        let s = mouth.say_tone(&reply, Tone::Hard);
        let first = s.first_audio_ms(Duration::from_secs(10)).ok_or_else(|| anyhow!("no audio played"))?;
        s.wait();
        let total = first.saturating_sub(speech_end);
        eprintln!(
            "run {i}: heard \"{text}\" · wake @{} ms · endpoint {} ms · answer {} ms · voice {} ms · TOTAL {} ms {}",
            woke_ms.unwrap_or(0),
            final_ms.saturating_sub(speech_end),
            a1 - a0,
            first.saturating_sub(a1),
            total,
            if total < 1500 { "✓" } else { "✗" }
        );
        totals.push(Some(total));
    }
    let ok: Vec<u64> = totals.iter().flatten().copied().collect();
    if ok.is_empty() {
        eprintln!("no successful runs");
        return Ok(ExitCode::FAILURE);
    }
    let avg = ok.iter().sum::<u64>() / ok.len() as u64;
    eprintln!("result: {}/{} runs understood · avg {avg} ms from end of speech to Loki's voice (target < 1500)", ok.len(), runs);
    Ok(if ok.len() == runs && avg < 1500 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

// ---------------------------------------------------------------- approvals

/// Asks out loud, listens for the answer. Same strict parser as typing.
pub struct VoiceApprover {
    pub mouth: Arc<Mouth>,
    pub ears: Arc<Mutex<Ears>>,
}

/// Turn a preview like `sim.message.send to="Ravi" text="Hi"` into speech.
pub(crate) fn speakable(preview: &str) -> String {
    preview.replace(['"', '_'], " ").replace('=', " ").replace("sim.", "").replace('.', " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

#[async_trait]
impl Approver for VoiceApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Answer {
        let (mouth, ears, req) = (self.mouth.clone(), self.ears.clone(), req.clone());
        tokio::task::spawn_blocking(move || {
            let secs = req.expires_ms.saturating_sub(req.created_ms) / 1000;
            eprintln!("\n⚠  Loki wants to do this [{}]:\n   {}", req.risk, req.preview);
            let mut line = format!("I need your OK. {}.", speakable(&req.preview));
            if req.readback {
                line.push_str(" This may not be reversible.");
            }
            line.push_str(" Say yes to approve.");
            mouth.say_tone(&line, Tone::Hard).wait();
            let ears = ears.lock().unwrap();
            while ears.events.try_recv().is_ok() {} // drop anything heard while talking
            ears.command(EarCmd::ListenNow { timeout_ms: (secs.max(4) * 1000).min(8000) });
            eprint!("   listening for yes/no… ");
            let deadline = Instant::now() + Duration::from_secs(secs.max(5) + 10);
            while Instant::now() < deadline {
                match ears.events.recv_timeout(Duration::from_millis(200)) {
                    Ok(EarEvent::Final { text, .. }) => {
                        let a = parse_answer(&text);
                        eprintln!("heard \"{text}\" → {a:?}");
                        let reply = if a == Answer::Yes { "Done deal." } else { "Okay, I won't." };
                        mouth.say_tone(reply, Tone::Hard).wait();
                        return a;
                    }
                    Ok(EarEvent::NoSpeech) => break,
                    _ => {}
                }
            }
            eprintln!("nothing heard → not doing it");
            mouth.say_tone("No answer. I won't do it.", Tone::Soft).wait();
            Answer::Timeout
        })
        .await
        .unwrap_or(Answer::Timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at() -> chrono::DateTime<chrono::Local> {
        chrono::Local.with_ymd_and_hms(2026, 12, 16, 15, 7, 0).unwrap()
    }

    #[test]
    fn time_and_date_are_instant() {
        assert_eq!(instant_answer_at("what time is it", at()).unwrap(), "It's 3:07 PM.");
        assert_eq!(instant_answer_at("Hey Loki, what's the time?", at()).unwrap(), "It's 3:07 PM.");
        assert_eq!(instant_answer_at("what's the date today", at()).unwrap(), "It's Wednesday, 16 December.");
        assert_eq!(instant_answer_at("stop", at()).unwrap(), "");
    }

    #[test]
    fn questions_about_the_day_are_not_the_date() {
        assert_eq!(instant_answer_at("what did you do today", at()), None);
        assert_eq!(instant_answer_at("what have you done today", at()), None);
        assert!(instant_answer_at("what day is it today", at()).is_some());
    }

    #[test]
    fn everything_else_goes_to_the_brain() {
        assert!(instant_answer_at("what time is it in tokyo", at()).is_none());
        assert!(instant_answer_at("book a meeting for tomorrow", at()).is_none());
        assert!(instant_answer_at("how much time do I need to boil an egg and why", at()).is_none());
        assert!(instant_answer_at("stop the music and open spotify then play jazz", at()).is_none());
    }

    #[test]
    fn previews_read_naturally() {
        assert_eq!(speakable(r#"sim.message.send to="Ravi" text="Hi there""#), "message send to Ravi text Hi there");
    }
}
