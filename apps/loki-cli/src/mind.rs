//! `loki memory …` and `loki skill …`: see, correct and delete what Loki knows.

use anyhow::Result;
use clap::Subcommand;
use loki_core::Config;
use loki_memory::{MemoryStore, Origin};
use loki_skills::SkillStore;
use std::process::ExitCode;

#[derive(Subcommand)]
pub enum MemoryCmd {
    /// Everything Loki remembers.
    List,
    /// Remember something ("Ravi is my manager").
    Add {
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Search by topic.
    Find {
        #[arg(required = true, num_args = 1..)]
        topic: Vec<String>,
    },
    /// Replace one item's text (id from `list`).
    Edit {
        id: String,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Forget by id, topic, or `everything`. Verified across every store.
    Forget {
        #[arg(required = true, num_args = 1..)]
        what: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum SkillCmd {
    /// Skills you've taught.
    List,
    /// Show a skill's steps.
    Show { name: Vec<String> },
    /// Delete a skill.
    Delete { name: Vec<String> },
}

fn memory() -> Result<MemoryStore> {
    MemoryStore::open(&loki_core::loki_home().join("memory.db"), Some(Config::trace_dir()))
}

fn skills() -> Result<SkillStore> {
    SkillStore::open(&loki_core::loki_home().join("skills.db"))
}

fn print(m: &loki_memory::Memory) {
    let age = loki_core::now_ms().saturating_sub(m.verified_ms) / 60_000;
    let exp = m.expires_ms.map(|e| format!("  expires in {} h", e.saturating_sub(loki_core::now_ms()) / 3_600_000)).unwrap_or_default();
    println!("{}  {:<10} {:<8} {}  ({} min ago{exp})", &m.id[..8.min(m.id.len())], m.layer.as_str(), m.origin.as_str(), m.text, age);
}

pub fn memory_cmd(cmd: MemoryCmd) -> Result<ExitCode> {
    let m = memory()?;
    match cmd {
        MemoryCmd::List => {
            let all = m.list()?;
            if all.is_empty() {
                println!("nothing remembered yet");
            }
            all.iter().for_each(print);
        }
        MemoryCmd::Add { text } => {
            let r = m.remember(&text.join(" "), Origin::Said, None)?;
            if let Some(old) = r.replaced {
                println!("replaced: {}", old.text);
            }
            print(&r.memory);
        }
        MemoryCmd::Find { topic } => m.recall(&topic.join(" "), 20, None)?.iter().for_each(print),
        MemoryCmd::Edit { id, text } => {
            let full = m.list()?.into_iter().find(|x| x.id.starts_with(&id)).map(|x| x.id).unwrap_or(id);
            print(&m.correct(&full, &text.join(" "))?);
        }
        MemoryCmd::Forget { what } => {
            let what = what.join(" ");
            let id = m.list()?.into_iter().find(|x| x.id.starts_with(&what) && what.len() >= 6).map(|x| x.id);
            let r = m.forget(id.as_deref().unwrap_or(&what))?;
            for x in &r.removed {
                println!("forgot  {}", x.text);
            }
            println!(
                "{} removed · index rows {} · cached copies {} · trace lines {} · {}",
                r.removed.len(),
                r.index_rows,
                r.cache_entries,
                r.trace_lines,
                if r.verified { "verified gone everywhere" } else { "NOT fully verified" }
            );
            if !r.verified {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn skill_cmd(cmd: SkillCmd) -> Result<ExitCode> {
    let s = skills()?;
    match cmd {
        SkillCmd::List => {
            let all = s.list()?;
            if all.is_empty() {
                println!("no skills yet: in `loki run`, say \"learn a skill called <name>\"");
            }
            for k in all {
                println!("{:<24} {:>2} steps  used {}×{}", k.name, k.steps.len(), k.uses, if k.slot().is_some() { "  (takes text)" } else { "" });
            }
        }
        SkillCmd::Show { name } => match s.get(&name.join(" "))? {
            Some(k) => {
                for (i, st) in k.steps.iter().enumerate() {
                    println!("{}. {} {}", i + 1, st.capability, st.args);
                }
            }
            None => println!("no skill called {}", name.join(" ")),
        },
        SkillCmd::Delete { name } => println!("{}", if s.delete(&name.join(" "))? { "deleted" } else { "no such skill" }),
    }
    Ok(ExitCode::SUCCESS)
}
