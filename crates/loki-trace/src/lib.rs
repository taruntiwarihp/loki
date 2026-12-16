//! Flight recorder. One JSONL file per trace under `~/.loki/traces/`.
//!
//! Every event is redacted *before* it is written. By default, user and model
//! text is stored only as a SHA-256 hash and length; raw (still redacted)
//! text is opt-in via `trace.raw_content`. Each line is flushed as soon as it
//! is written, so a crash never loses earlier events.

mod redact;

pub use redact::{redact_str, redact_value};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Trace schema version.
pub const SCHEMA_VERSION: u8 = 1;

/// Pipeline stage an event belongs to (matches PLAN.md §7c).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Input,
    Context,
    Plan,
    Model,
    Policy,
    Approval,
    Execute,
    Verify,
    Output,
    System,
}

impl Stage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Stage::Input => "input",
            Stage::Context => "context",
            Stage::Plan => "plan",
            Stage::Model => "model",
            Stage::Policy => "policy",
            Stage::Approval => "approval",
            Stage::Execute => "execute",
            Stage::Verify => "verify",
            Stage::Output => "output",
            Stage::System => "system",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Schema version.
    pub v: u8,
    pub trace_id: String,
    pub seq: u32,
    /// Wall clock, ms since epoch.
    pub ts_ms: u64,
    /// Milliseconds since the trace started.
    pub t_ms: u64,
    pub stage: Stage,
    pub kind: String,
    #[serde(default)]
    pub data: Value,
}

pub struct Recorder {
    trace_id: String,
    start: Instant,
    seq: AtomicU32,
    raw_content: bool,
    file: Option<Mutex<File>>,
    path: Option<PathBuf>,
}

impl Recorder {
    /// Start a new trace in `dir`. When `enabled` is false nothing is written,
    /// but events are still built (and returned) so callers behave the same.
    pub fn new(dir: &Path, enabled: bool, raw_content: bool) -> Result<Self> {
        let trace_id = format!("{}-{}", loki_core::now_ms(), &loki_core::new_id()[..8]);
        let (file, path) = if enabled {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating trace dir {}", dir.display()))?;
            let path = dir.join(format!("{trace_id}.jsonl"));
            let f = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            (Some(Mutex::new(f)), Some(path))
        } else {
            (None, None)
        };
        Ok(Self { trace_id, start: Instant::now(), seq: AtomicU32::new(0), raw_content, file, path })
    }

    pub fn disabled() -> Self {
        Self {
            trace_id: format!("{}-off", loki_core::now_ms()),
            start: Instant::now(),
            seq: AtomicU32::new(0),
            raw_content: false,
            file: None,
            path: None,
        }
    }

    pub fn id(&self) -> &str {
        &self.trace_id
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Record an event. `data` is redacted before it is stored.
    pub fn emit(&self, stage: Stage, kind: &str, mut data: Value) -> TraceEvent {
        redact_value(&mut data);
        let ev = TraceEvent {
            v: SCHEMA_VERSION,
            trace_id: self.trace_id.clone(),
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
            ts_ms: loki_core::now_ms(),
            t_ms: self.elapsed_ms(),
            stage,
            kind: kind.to_string(),
            data,
        };
        if let Some(file) = &self.file {
            if let Ok(line) = serde_json::to_string(&ev) {
                if let Ok(mut f) = file.lock() {
                    // Tracing must never crash the assistant: ignore IO errors.
                    let _ = writeln!(f, "{line}");
                    let _ = f.flush();
                }
            }
        }
        ev
    }

    /// How a piece of user/model text is stored: hash + length by default,
    /// redacted text only when raw capture is opted in.
    pub fn content(&self, text: &str) -> Value {
        let mut v = json!({ "sha256": sha256_hex(text), "chars": text.chars().count() });
        if self.raw_content {
            v["text"] = Value::String(redact_str(text));
        }
        v
    }
}

pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read all events of one trace file (skips unreadable lines).
pub fn read_trace(path: &Path) -> Result<Vec<TraceEvent>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(BufReader::new(f)
        .lines()
        .map_while(|l| l.ok())
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect())
}

/// Trace files in `dir`, oldest first.
pub fn list_traces(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    // Trace ids start with a millisecond timestamp, so name order = time order.
    files.sort();
    Ok(files)
}

/// Find a trace by id prefix, or `last`.
pub fn find_trace(dir: &Path, id: &str) -> Result<PathBuf> {
    let files = list_traces(dir)?;
    let found = if id == "last" {
        files.last().cloned()
    } else {
        files.iter().rev().find(|p| p.file_stem().is_some_and(|s| s.to_string_lossy().starts_with(id))).cloned()
    };
    found.with_context(|| format!("no trace matching '{id}' in {}", dir.display()))
}

/// Human-readable timeline.
pub fn render_timeline(events: &[TraceEvent]) -> String {
    let mut out = String::new();
    if let Some(first) = events.first() {
        out.push_str(&format!("trace {}  ({} events)\n", first.trace_id, events.len()));
    }
    let mut prev = 0u64;
    for e in events {
        let data = if e.data.is_null() || e.data == json!({}) { String::new() } else { e.data.to_string() };
        out.push_str(&format!(
            "{:>7} ms  (+{:>5})  {:<8} {:<20} {}\n",
            e.t_ms,
            e.t_ms.saturating_sub(prev),
            e.stage.as_str(),
            e.kind,
            truncate(&data, 160)
        ));
        prev = e.t_ms;
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("loki-trace-test-{}", loki_core::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn writes_redacted_events_and_reads_them_back() {
        let dir = tmp_dir();
        let rec = Recorder::new(&dir, true, false).unwrap();
        rec.emit(Stage::Input, "request_received", json!({ "content": rec.content("my secret plan") }));
        rec.emit(Stage::Model, "provider_selected", json!({ "engine": "fake", "api_key": "sk-abcdefghijklmnopqrstuvwxyz" }));
        let path = find_trace(&dir, "last").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("my secret plan"), "raw text must not be stored by default");
        assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz"), "keys must be redacted");
        let events = read_trace(&path).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[1].seq, 1);
        assert_eq!(events[0].data["content"]["chars"], 14);
        assert!(render_timeline(&events).contains("provider_selected"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn raw_content_is_opt_in_and_still_redacted() {
        let dir = tmp_dir();
        let rec = Recorder::new(&dir, true, true).unwrap();
        let v = rec.content("email me at tony@stark.com");
        assert_eq!(v["text"], "email me at [EMAIL]");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn disabled_recorder_writes_nothing() {
        let rec = Recorder::disabled();
        let ev = rec.emit(Stage::System, "noop", json!({}));
        assert_eq!(ev.kind, "noop");
        assert!(rec.path().is_none());
    }

    #[test]
    fn find_trace_by_prefix() {
        let dir = tmp_dir();
        let rec = Recorder::new(&dir, true, false).unwrap();
        rec.emit(Stage::System, "x", json!({}));
        let id = rec.id().to_string();
        assert_eq!(find_trace(&dir, &id[..10]).unwrap(), rec.path().unwrap());
        assert!(find_trace(&dir, "nope").is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
