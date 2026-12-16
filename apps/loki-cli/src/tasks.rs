//! `loki task …`, `loki sim …`, `loki trace replay` — Phase 1 safety foundation.
//! Only simulated capabilities are registered so far: nothing here touches
//! the real world.

use anyhow::Result;
use async_trait::async_trait;
use clap::{Subcommand, ValueEnum};
use loki_core::Config;
use loki_kernel::{parse_answer, Answer, ApprovalRequest};
use loki_registry::Registry;
use loki_sim::SimWorld;
use loki_trace::Recorder;
use loki_workflow::{Approver, Engine, StepSpec, TaskStatus};
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand)]
pub enum TaskCmd {
    /// Run a demo task (read time → save note → send message → flaky step).
    Demo {
        #[arg(long, value_enum, default_value_t = ApproveMode::Ask)]
        approve: ApproveMode,
    },
    /// Recover after a crash and continue every unfinished task.
    Resume {
        #[arg(long, value_enum, default_value_t = ApproveMode::Ask)]
        approve: ApproveMode,
    },
    /// List recent tasks.
    List {
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
    },
    /// Show a task's steps (`last` or an id prefix).
    Show {
        #[arg(default_value = "last")]
        id: String,
    },
    /// Cancel a task.
    Cancel { id: String },
    /// Tell Loki whether an uncertain step really happened.
    Resolve {
        /// Step id.
        step: String,
        #[arg(value_enum)]
        happened: Happened,
    },
}

#[derive(Subcommand)]
pub enum SimCmd {
    /// Show messages the simulated world has "sent".
    Outbox,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ApproveMode {
    /// Ask on the terminal (type "yes" to approve).
    Ask,
    /// Answer yes automatically. Simulated tools only.
    Yes,
    /// Answer no automatically.
    No,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Happened {
    Yes,
    No,
}

fn world() -> Result<Arc<SimWorld>> {
    SimWorld::open(&loki_core::loki_home().join("sim"))
}

pub fn registry() -> Result<Arc<Registry>> {
    let mut reg = Registry::new();
    loki_sim::register_all(&mut reg, world()?)?;
    Ok(Arc::new(reg))
}

fn engine() -> Result<Engine> {
    Engine::open(&loki_core::loki_home().join("loki.db"), registry()?)
}

fn recorder() -> Result<Recorder> {
    let cfg = Config::load()?;
    if cfg.trace.enabled {
        Recorder::new(&Config::trace_dir(), true, cfg.trace.raw_content)
    } else {
        Ok(Recorder::disabled())
    }
}

struct TerminalApprover(ApproveMode);

#[async_trait]
impl Approver for TerminalApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Answer {
        eprintln!("\n⚠  Loki wants to do this [{}]:\n   {}", req.risk, req.preview);
        if req.readback {
            eprintln!("   Read back: this moves money or credentials and may not be reversible.");
        }
        let secs = req.expires_ms.saturating_sub(req.created_ms) / 1000;
        match self.0 {
            ApproveMode::Yes => {
                eprintln!("   → auto-approved (--approve yes)");
                Answer::Yes
            }
            ApproveMode::No => {
                eprintln!("   → auto-declined (--approve no)");
                Answer::No
            }
            ApproveMode::Ask => {
                eprint!("   Approve? Type \"yes\" within {secs}s: ");
                let _ = std::io::stderr().flush();
                let line = tokio::task::spawn_blocking(|| {
                    let mut s = String::new();
                    std::io::stdin().read_line(&mut s).map(|_| s)
                });
                match tokio::time::timeout(Duration::from_secs(secs.max(1)), line).await {
                    Ok(Ok(Ok(s))) => parse_answer(&s),
                    Ok(_) => Answer::No,
                    Err(_) => {
                        eprintln!("\n   → no answer in time: not doing it");
                        Answer::Timeout
                    }
                }
            }
        }
    }
}

/// The Phase 1 demo plan (time → note → send → flaky), with any approver.
pub async fn demo(approver: &dyn Approver, source: &str) -> Result<ExitCode> {
    let e = engine()?;
    let rec = recorder()?;
    let plan = vec![
        StepSpec::new("sim.time.read", json!({})),
        StepSpec::new("sim.note.append", json!({ "text": "Phase 1 summary: kernel, workflow, trace replay." })).after(&[0]),
        StepSpec::new("sim.message.send", json!({ "to": "Ravi", "text": "Phase 1 summary is ready." })).after(&[1]),
        StepSpec::new("sim.flaky", json!({ "fail_times": 1 })),
    ];
    let tid = e.create_task(source, "Phase 1 demo", plan, None, &rec)?;
    eprintln!("task {tid} created (trace {})", rec.id());
    let status = e.run(&tid, approver, &rec).await?;
    print_task(&e, &tid)?;
    eprintln!("task {} → {status}", short(&tid));
    Ok(ExitCode::SUCCESS)
}

pub async fn run(cmd: TaskCmd) -> Result<ExitCode> {
    match cmd {
        TaskCmd::Demo { approve } => demo(&TerminalApprover(approve), "cli").await,
        TaskCmd::Resume { approve } => {
            let e = engine()?;
            let rec = recorder()?;
            let ids = e.recover(&rec).await?;
            if ids.is_empty() {
                println!("nothing to resume");
            }
            for tid in ids {
                let status = e.run(&tid, &TerminalApprover(approve), &rec).await?;
                print_task(&e, &tid)?;
                eprintln!("task {} → {status}", short(&tid));
            }
            Ok(ExitCode::SUCCESS)
        }
        TaskCmd::List { limit } => {
            let e = engine()?;
            for t in e.list_tasks(limit)? {
                println!("{}  {:<20} v{}  {}", short(&t.id), t.status.as_str(), t.plan_version, t.title);
            }
            Ok(ExitCode::SUCCESS)
        }
        TaskCmd::Show { id } => {
            let e = engine()?;
            let t = e.find_task(&id)?;
            print_task(&e, &t.id)?;
            Ok(ExitCode::SUCCESS)
        }
        TaskCmd::Cancel { id } => {
            let e = engine()?;
            let t = e.find_task(&id)?;
            e.cancel(&t.id, &recorder()?)?;
            println!("task {} cancelled", short(&t.id));
            Ok(ExitCode::SUCCESS)
        }
        TaskCmd::Resolve { step, happened } => {
            let e = engine()?;
            e.resolve_unknown(&step, matches!(happened, Happened::Yes), &recorder()?)?;
            println!("recorded");
            Ok(ExitCode::SUCCESS)
        }
    }
}

pub fn sim(cmd: SimCmd) -> Result<ExitCode> {
    match cmd {
        SimCmd::Outbox => {
            let recs = world()?.records("outbox");
            println!("{} message(s) in the simulated outbox", recs.len());
            for r in recs {
                println!("  to {} · \"{}\" · attempt {}", r["to"], r["text"].as_str().unwrap_or(""), r["attempt"]);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

pub async fn replay(id: &str) -> Result<ExitCode> {
    let path = loki_trace::find_trace(&Config::trace_dir(), id)?;
    let events = loki_trace::read_trace(&path)?;
    let reg = registry()?;
    let report = loki_workflow::replay(&events, &reg).await?;
    print!("{}", report.render());
    Ok(if report.reproduced() { ExitCode::SUCCESS } else { ExitCode::from(2) })
}

fn print_task(e: &Engine, tid: &str) -> Result<()> {
    let t = e.task(tid)?;
    println!("task {}  {}  \"{}\"", short(&t.id), t.status, t.title);
    for s in e.steps(tid)? {
        println!(
            "  {:>2}  {:<18} {:<17} {:<22} attempts {}  {}",
            s.seq,
            s.capability,
            s.status.as_str(),
            s.result_state.map(|r| format!("{r:?}")).unwrap_or_else(|| "-".into()),
            s.attempts,
            s.result_summary.unwrap_or_default()
        );
    }
    if t.status == TaskStatus::OutcomeUnknown {
        println!("  ↳ some steps could not be confirmed. Check, then run: loki task resolve <step-id> yes|no");
        for s in e.steps(tid)?.into_iter().filter(|s| s.status == loki_workflow::StepStatus::OutcomeUnknown) {
            println!("    step {} id {}", s.seq, s.id);
        }
    }
    Ok(())
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}
