//! `loki` command line.
//!
//!   loki run                      everything: voice, orb, hands, approvals
//!   loki ask "hi"                 stream a reply (traced)
//!   loki ask -p fake "hi"         offline provider
//!   loki voice run | say | listen | bench | approve | doctor
//!   loki task demo | resume | list | show | cancel | resolve
//!   loki trace list | view | replay [id|last]
//!   loki memory list | add | find | edit | forget
//!   loki skill list | show | delete
//!   loki sim outbox
//!   loki config init | show | path

mod live;
mod mind;
mod tasks;
mod voice;

use anyhow::Result;
use clap::{Parser, Subcommand};
use futures::StreamExt;
use loki_core::Config;
use loki_llm::{ChatRequest, Delta, Message};
use loki_trace::{Recorder, Stage};
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "loki", version, about = "Loki: your voice-first AI")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start Loki: wake word, orb, hands, spoken approvals.
    Run(live::RunArgs),
    /// Ask Loki something and stream the answer.
    Ask {
        /// Provider override: claude_cli, openrouter or fake.
        #[arg(short, long)]
        provider: Option<String>,
        /// Do not write a trace for this request.
        #[arg(long)]
        no_trace: bool,
        /// The question.
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// Talk to Loki: wake word, speech, spoken answers and approvals.
    Voice {
        #[command(subcommand)]
        cmd: voice::VoiceCmd,
    },
    /// Inspect the flight recorder.
    Trace {
        #[command(subcommand)]
        cmd: TraceCmd,
    },
    /// Manage ~/.loki/config.toml.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Durable tasks: demo, resume after a crash, list, show, cancel.
    Task {
        #[command(subcommand)]
        cmd: tasks::TaskCmd,
    },
    /// What Loki remembers: list, add, find, edit, forget.
    Memory {
        #[command(subcommand)]
        cmd: mind::MemoryCmd,
    },
    /// Skills you've taught: list, show, delete.
    Skill {
        #[command(subcommand)]
        cmd: mind::SkillCmd,
    },
    /// Inspect the simulated world.
    Sim {
        #[command(subcommand)]
        cmd: tasks::SimCmd,
    },
}

#[derive(Subcommand)]
enum TraceCmd {
    /// List recent traces.
    List {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Show one trace as a timeline (`last` or an id prefix).
    View {
        #[arg(default_value = "last")]
        id: String,
    },
    /// Re-run a traced task with simulated tools and compare decisions.
    Replay {
        #[arg(default_value = "last")]
        id: String,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write the default config if missing.
    Init,
    /// Print the effective config.
    Show,
    /// Print the config file path.
    Path,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("loki: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.cmd {
        Cmd::Ask { provider, no_trace, prompt } => ask(provider.as_deref(), no_trace, &prompt.join(" ")).await,
        Cmd::Trace { cmd: TraceCmd::List { limit } } => {
            let files = loki_trace::list_traces(&Config::trace_dir())?;
            if files.is_empty() {
                println!("no traces yet in {}", Config::trace_dir().display());
            }
            for f in files.iter().rev().take(limit) {
                let events = loki_trace::read_trace(f).unwrap_or_default();
                let last = events.last();
                println!(
                    "{}  {:>3} events  {:>6} ms  {}",
                    f.file_stem().unwrap_or_default().to_string_lossy(),
                    events.len(),
                    last.map(|e| e.t_ms).unwrap_or(0),
                    last.map(|e| e.kind.as_str()).unwrap_or("-"),
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Trace { cmd: TraceCmd::View { id } } => {
            let path = loki_trace::find_trace(&Config::trace_dir(), &id)?;
            print!("{}", loki_trace::render_timeline(&loki_trace::read_trace(&path)?));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Trace { cmd: TraceCmd::Replay { id } } => tasks::replay(&id).await,
        Cmd::Run(args) => live::run(args).await,
        Cmd::Memory { cmd } => mind::memory_cmd(cmd),
        Cmd::Skill { cmd } => mind::skill_cmd(cmd),
        Cmd::Voice { cmd } => voice::run(cmd).await,
        Cmd::Task { cmd } => tasks::run(cmd).await,
        Cmd::Sim { cmd } => tasks::sim(cmd),
        Cmd::Config { cmd } => {
            match cmd {
                ConfigCmd::Init => println!("{}", Config::init()?.display()),
                ConfigCmd::Show => print!("{}", config_string(&Config::load()?)),
                ConfigCmd::Path => println!("{}", Config::path().display()),
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn config_string(c: &Config) -> String {
    // Config holds no secrets (keys come from env), so it is safe to print.
    serde_json::to_string_pretty(c).map(|s| s + "\n").unwrap_or_default()
}

async fn ask(provider_override: Option<&str>, no_trace: bool, prompt: &str) -> Result<ExitCode> {
    let cfg = Config::load()?;
    let rec = if no_trace || !cfg.trace.enabled {
        Recorder::disabled()
    } else {
        Recorder::new(&Config::trace_dir(), true, cfg.trace.raw_content)?
    };

    rec.emit(Stage::Input, "request_received", json!({ "modality": "cli", "content": rec.content(prompt) }));

    let provider = match loki_llm::from_config(&cfg.llm, provider_override) {
        Ok(p) => p,
        Err(e) => {
            rec.emit(Stage::Model, "error", json!({ "phase": "provider_init", "error": format!("{e:#}") }));
            return Err(e);
        }
    };
    rec.emit(Stage::Model, "provider_selected", json!({ "engine": provider.name(), "model": provider.model() }));

    let req = ChatRequest { system: Some(cfg.llm.system_prompt.clone()), messages: vec![Message::user(prompt)] };
    rec.emit(Stage::Model, "request_sent", json!({ "messages": req.messages.len() }));

    let mut stream = match provider.stream(req).await {
        Ok(s) => s,
        Err(e) => {
            rec.emit(Stage::Model, "error", json!({ "phase": "request", "error": format!("{e:#}") }));
            return Err(e);
        }
    };

    let mut answer = String::new();
    let mut first_token_ms: Option<u64> = None;
    let mut out = std::io::stdout();
    let mut failed: Option<anyhow::Error> = None;

    while let Some(item) = stream.next().await {
        match item {
            Ok(Delta::Started { model }) => {
                rec.emit(Stage::Model, "stream_started", json!({ "model": model }));
            }
            Ok(Delta::Text(t)) => {
                if first_token_ms.is_none() {
                    let ev = rec.emit(Stage::Model, "first_token", json!({}));
                    first_token_ms = Some(ev.t_ms);
                }
                answer.push_str(&t);
                print!("{t}");
                let _ = out.flush();
            }
            Ok(Delta::Done { usage }) => {
                rec.emit(Stage::Model, "completed", json!({ "usage": usage, "chars": answer.chars().count() }));
                break;
            }
            Err(e) => {
                rec.emit(Stage::Model, "error", json!({ "phase": "stream", "error": format!("{e:#}") }));
                failed = Some(e);
                break;
            }
        }
    }
    if !answer.is_empty() && !answer.ends_with('\n') {
        println!();
    }

    if let Some(e) = failed {
        eprintln!("loki: {e:#}");
        footer(&rec, first_token_ms);
        return Ok(ExitCode::FAILURE);
    }
    rec.emit(Stage::Output, "response_delivered", json!({ "content": rec.content(&answer) }));
    footer(&rec, first_token_ms);
    Ok(ExitCode::SUCCESS)
}

fn footer(rec: &Recorder, first_token_ms: Option<u64>) {
    let ft = first_token_ms.map(|m| format!("{m} ms")).unwrap_or_else(|| "-".into());
    let id = if rec.path().is_some() { rec.id() } else { "off" };
    eprintln!("\x1b[2m[trace {id} · first token {ft} · total {} ms]\x1b[0m", rec.elapsed_ms());
}
