//! Loki's long-term memory.
//!
//! Not a chat log: small, sourced items in layers.
//!
//! | Layer      | Holds                                   | Example                       |
//! |------------|-----------------------------------------|-------------------------------|
//! | entity     | people, places, things                  | "Ravi is my manager"          |
//! | preference | likes, habits you told it               | "I prefer Chrome"             |
//! | semantic   | facts and app knowledge                 | "the wifi password is on the fridge" |
//! | episodic   | what Loki did (expires after 30 days)   | "Opened Notepad and typed it" |
//!
//! Learned skills (the procedural layer) live in `loki-skills`.
//!
//! Every item records where it came from (`said` by you, `observed` by
//! Loki, or `inferred`), a confidence, when it was created and last
//! confirmed, and an optional expiry. Inferred items are never spoken as
//! facts.
//!
//! **Forgetting is verified.** Each item exists in the table, the search
//! index, the recall cache and (if raw tracing is on) trace files. `forget`
//! removes it from all of them and then checks every store again.
//!
//! Passwords, one-time codes, card numbers and API keys are refused outright.

pub mod caps;

use anyhow::{bail, Result};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const EPISODE_TTL_MS: u64 = 30 * 24 * 3600 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Entity,
    Preference,
    Semantic,
    Episodic,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Entity => "entity",
            Self::Preference => "preference",
            Self::Semantic => "semantic",
            Self::Episodic => "episodic",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "entity" => Self::Entity,
            "preference" => Self::Preference,
            "semantic" => Self::Semantic,
            "episodic" => Self::Episodic,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// You said it.
    Said,
    /// Loki saw it happen (its own actions).
    Observed,
    /// Loki guessed it. Never presented as fact.
    Inferred,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Said => "said",
            Self::Observed => "observed",
            Self::Inferred => "inferred",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "observed" => Self::Observed,
            "inferred" => Self::Inferred,
            _ => Self::Said,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Memory {
    pub id: String,
    pub layer: Layer,
    /// What it's about ("ravi", "favorite browser"); used to update instead of duplicate.
    pub subject: Option<String>,
    /// In your words ("Ravi is my manager").
    pub text: String,
    pub origin: Origin,
    pub confidence: f32,
    pub created_ms: u64,
    pub verified_ms: u64,
    pub expires_ms: Option<u64>,
}

impl Memory {
    /// Loki's side of it: "Ravi is your manager".
    pub fn spoken(&self) -> String {
        to_second_person(&self.text)
    }
}

#[derive(Debug)]
pub struct Remembered {
    pub memory: Memory,
    /// The item this one replaced (same subject), if any.
    pub replaced: Option<Memory>,
}

#[derive(Debug, Default, Serialize)]
pub struct ForgetReport {
    pub removed: Vec<Memory>,
    pub index_rows: usize,
    pub cache_entries: usize,
    pub trace_lines: usize,
    /// Every store re-checked after deletion and nothing was left.
    pub verified: bool,
}

pub struct MemoryStore {
    db: Mutex<Connection>,
    /// Recent recall results (query → items). A derived copy, so forgetting must clear it.
    cache: Mutex<HashMap<String, Vec<Memory>>>,
    /// Trace directory to scrub when raw content tracing is on.
    trace_dir: Option<PathBuf>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memories (
    id TEXT PRIMARY KEY,
    layer TEXT NOT NULL,
    subject TEXT,
    text TEXT NOT NULL,
    origin TEXT NOT NULL,
    confidence REAL NOT NULL,
    created_ms INTEGER NOT NULL,
    verified_ms INTEGER NOT NULL,
    expires_ms INTEGER
);
CREATE INDEX IF NOT EXISTS memories_subject ON memories(layer, subject);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(id UNINDEXED, text, tokenize = 'porter');
";

impl MemoryStore {
    pub fn open(path: &Path, trace_dir: Option<PathBuf>) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        Self::init(Connection::open(path)?, trace_dir)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(db: Connection, trace_dir: Option<PathBuf>) -> Result<Self> {
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db), cache: Default::default(), trace_dir })
    }

    /// Store something you said. Same subject → the old item is replaced.
    pub fn remember(&self, text: &str, origin: Origin, ttl_ms: Option<u64>) -> Result<Remembered> {
        let text = tidy(text);
        if text.is_empty() {
            bail!("there's nothing to remember");
        }
        if is_secret(&text) {
            bail!("I don't keep passwords, codes, card numbers or keys. A password manager is the right place for those.");
        }
        let (layer, subject) = classify(&text);
        self.put(layer, subject, &text, origin, if origin == Origin::Inferred { 0.5 } else { 1.0 }, ttl_ms)
    }

    /// Record something Loki did (episodic, expires after 30 days).
    pub fn log_episode(&self, text: &str) -> Result<Memory> {
        Ok(self.put(Layer::Episodic, None, &tidy(text), Origin::Observed, 1.0, Some(EPISODE_TTL_MS))?.memory)
    }

    fn put(&self, layer: Layer, subject: Option<String>, text: &str, origin: Origin, confidence: f32, ttl_ms: Option<u64>) -> Result<Remembered> {
        let now = loki_core::now_ms();
        let expires = ttl_ms.map(|t| now + t);
        let db = self.db.lock().unwrap();
        // Exact same text: just confirm it again.
        let same: Option<String> = db.query_row("SELECT id FROM memories WHERE lower(text) = lower(?1)", [text], |r| r.get(0)).optional()?;
        if let Some(id) = same {
            db.execute("UPDATE memories SET verified_ms = ?2, expires_ms = ?3 WHERE id = ?1", params![id, now, expires])?;
            drop(db);
            return Ok(Remembered { memory: self.get(&id)?.expect("just updated"), replaced: None });
        }
        let replaced = match &subject {
            Some(s) => db
                .query_row("SELECT id FROM memories WHERE layer = ?1 AND subject = ?2", params![layer.as_str(), s], |r| r.get::<_, String>(0))
                .optional()?,
            None => None,
        };
        drop(db);
        let replaced = match replaced {
            Some(id) => {
                let old = self.get(&id)?;
                self.delete_everywhere(&id, old.as_ref().map(|m| m.text.as_str()))?;
                old
            }
            None => None,
        };
        let m = Memory { id: loki_core::new_id(), layer, subject, text: text.to_string(), origin, confidence, created_ms: now, verified_ms: now, expires_ms: expires };
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO memories (id, layer, subject, text, origin, confidence, created_ms, verified_ms, expires_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![m.id, m.layer.as_str(), m.subject, m.text, m.origin.as_str(), m.confidence, m.created_ms as i64, m.verified_ms as i64, m.expires_ms.map(|e| e as i64)],
        )?;
        db.execute("INSERT INTO memories_fts (id, text) VALUES (?1, ?2)", params![m.id, m.text])?;
        drop(db);
        self.cache.lock().unwrap().clear(); // results may change
        Ok(Remembered { memory: m, replaced })
    }

    fn row(r: &rusqlite::Row) -> rusqlite::Result<Memory> {
        Ok(Memory {
            id: r.get(0)?,
            layer: Layer::parse(&r.get::<_, String>(1)?).unwrap_or(Layer::Semantic),
            subject: r.get(2)?,
            text: r.get(3)?,
            origin: Origin::parse(&r.get::<_, String>(4)?),
            confidence: r.get::<_, f64>(5)? as f32,
            created_ms: r.get::<_, i64>(6)? as u64,
            verified_ms: r.get::<_, i64>(7)? as u64,
            expires_ms: r.get::<_, Option<i64>>(8)?.map(|e| e as u64),
        })
    }

    const COLS: &'static str = "id, layer, subject, text, origin, confidence, created_ms, verified_ms, expires_ms";

    pub fn get(&self, id: &str) -> Result<Option<Memory>> {
        let db = self.db.lock().unwrap();
        Ok(db.query_row(&format!("SELECT {} FROM memories WHERE id = ?1", Self::COLS), [id], Self::row).optional()?)
    }

    /// Everything, newest first (expired items are removed first).
    pub fn list(&self) -> Result<Vec<Memory>> {
        self.purge_expired()?;
        let db = self.db.lock().unwrap();
        let mut st = db.prepare(&format!("SELECT {} FROM memories ORDER BY verified_ms DESC", Self::COLS))?;
        let v = st.query_map([], Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }

    /// Items relevant to `query` (best first). Empty query → most recent.
    pub fn recall(&self, query: &str, k: usize, layer: Option<Layer>) -> Result<Vec<Memory>> {
        self.purge_expired()?;
        let key = format!("{:?}|{}|{}", layer, k, query.to_lowercase());
        if let Some(hit) = self.cache.lock().unwrap().get(&key) {
            return Ok(hit.clone());
        }
        let terms = search_terms(query);
        let db = self.db.lock().unwrap();
        let mut out: Vec<Memory> = if terms.is_empty() {
            let mut st = db.prepare(&format!("SELECT {} FROM memories ORDER BY verified_ms DESC", Self::COLS))?;
            let v = st.query_map([], Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            v
        } else {
            let fts = terms.iter().map(|t| format!("\"{t}\"*")).collect::<Vec<_>>().join(" OR ");
            let cols = Self::COLS.split(", ").map(|c| format!("m.{c}")).collect::<Vec<_>>().join(", ");
            let mut st = db.prepare(&format!(
                "SELECT {cols} FROM memories_fts f JOIN memories m ON m.id = f.id WHERE memories_fts MATCH ?1 ORDER BY bm25(memories_fts), m.verified_ms DESC"
            ))?;
            let v = st.query_map([fts], Self::row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            v
        };
        drop(db);
        if let Some(l) = layer {
            out.retain(|m| m.layer == l);
        }
        out.truncate(k);
        self.cache.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }

    /// Replace an item's text (you corrected it). It counts as said by you.
    pub fn correct(&self, id: &str, text: &str) -> Result<Memory> {
        let Some(old) = self.get(id)? else { bail!("no memory with id {id}") };
        if is_secret(text) {
            bail!("I don't keep passwords, codes, card numbers or keys.");
        }
        self.delete_everywhere(id, Some(&old.text))?;
        Ok(self.put(old.layer, old.subject, &tidy(text), Origin::Said, 1.0, old.expires_ms.map(|e| e.saturating_sub(loki_core::now_ms())))?.memory)
    }

    /// Forget by id, by topic ("ravi"), or `everything`.
    pub fn forget(&self, what: &str) -> Result<ForgetReport> {
        let targets: Vec<Memory> = if let Some(m) = self.get(what.trim())? {
            vec![m]
        } else if matches!(what.trim().to_lowercase().as_str(), "everything" | "all" | "it all" | "everything you know") {
            self.list()?
        } else {
            self.recall(what, 100, None)?
        };
        let mut rep = ForgetReport::default();
        for m in &targets {
            let (idx, cache, trace) = self.delete_everywhere(&m.id, Some(&m.text))?;
            rep.index_rows += idx;
            rep.cache_entries += cache;
            rep.trace_lines += trace;
        }
        rep.verified = targets.iter().all(|m| self.verify_forgotten(m).is_ok());
        rep.removed = targets;
        Ok(rep)
    }

    /// Remove one item from every store. Returns (index rows, cache entries, trace lines).
    fn delete_everywhere(&self, id: &str, text: Option<&str>) -> Result<(usize, usize, usize)> {
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM memories WHERE id = ?1", [id])?;
        let idx = db.execute("DELETE FROM memories_fts WHERE id = ?1", [id])?;
        drop(db);
        let mut cache = self.cache.lock().unwrap();
        let before: usize = cache.values().map(|v| v.len()).sum();
        cache.values_mut().for_each(|v| v.retain(|m| m.id != id));
        cache.retain(|_, v| !v.is_empty());
        let after: usize = cache.values().map(|v| v.len()).sum();
        drop(cache);
        let trace = match (text, &self.trace_dir) {
            (Some(t), Some(dir)) => scrub_traces(dir, t)?,
            _ => 0,
        };
        Ok((idx, before - after, trace))
    }

    /// Check every store for any trace of `m`.
    pub fn verify_forgotten(&self, m: &Memory) -> std::result::Result<(), String> {
        let db = self.db.lock().unwrap();
        let in_table: i64 = db.query_row("SELECT count(*) FROM memories WHERE id = ?1 OR text = ?2", params![m.id, m.text], |r| r.get(0)).unwrap_or(1);
        let in_index: i64 = db.query_row("SELECT count(*) FROM memories_fts WHERE id = ?1 OR text = ?2", params![m.id, m.text], |r| r.get(0)).unwrap_or(1);
        drop(db);
        if in_table > 0 {
            return Err("still in the memory table".into());
        }
        if in_index > 0 {
            return Err("still in the search index".into());
        }
        if self.cache.lock().unwrap().values().flatten().any(|c| c.id == m.id || c.text == m.text) {
            return Err("still in the recall cache".into());
        }
        if let Some(dir) = &self.trace_dir {
            if trace_contains(dir, &m.text) {
                return Err("still in a trace file".into());
            }
        }
        Ok(())
    }

    /// Expired items are forgotten properly, from every store.
    fn purge_expired(&self) -> Result<()> {
        let now = loki_core::now_ms() as i64;
        let expired: Vec<(String, String)> = {
            let db = self.db.lock().unwrap();
            let mut st = db.prepare("SELECT id, text FROM memories WHERE expires_ms IS NOT NULL AND expires_ms <= ?1")?;
            let v = st.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            v
        };
        for (id, text) in expired {
            self.delete_everywhere(&id, Some(&text))?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------- helpers

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

fn tidy(s: &str) -> String {
    let t = s.trim().trim_end_matches(['.', '!']).trim();
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Passwords, OTPs, card numbers, keys: never stored.
pub fn is_secret(text: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        re(r"(?i)\b(password|passcode|passwd|pin code|pin is|otp|one[- ]time code|cvv|card number|api key|secret key|private key|seed phrase|recovery phrase)\b|\b(?:\d[ -]?){13,19}\b|\bsk-[A-Za-z0-9_-]{10,}|\bgh[pousr]_[A-Za-z0-9]{20,}")
    });
    r.is_match(text)
}

/// Decide the layer and subject from the wording.
pub fn classify(text: &str) -> (Layer, Option<String>) {
    static ENT: OnceLock<Regex> = OnceLock::new();
    static MY: OnceLock<Regex> = OnceLock::new();
    static PREF: OnceLock<Regex> = OnceLock::new();
    let ent = ENT.get_or_init(|| re(r"(?i)^([a-z][a-z .'-]{0,40}?)\s+(?:is|was)\s+my\s+([a-z ]{2,40})$"));
    let my = MY.get_or_init(|| re(r"(?i)^my\s+([a-z ]{2,40}?)\s+(?:is|are)\s+(.+)$"));
    let pref = PREF.get_or_init(|| re(r"(?i)\b(i (?:really )?(?:like|love|prefer|hate|enjoy|don't like|do not like|usually|always|never)|my fav(?:ou)?rite)\b"));
    let t = text.trim();
    if let Some(m) = my.captures(t) {
        let what = m[1].trim().to_lowercase();
        let layer = if what.starts_with("fav") { Layer::Preference } else { Layer::Entity };
        return (layer, Some(what));
    }
    if let Some(m) = ent.captures(t) {
        return (Layer::Entity, Some(m[1].trim().to_lowercase()));
    }
    if pref.is_match(t) {
        return (Layer::Preference, None);
    }
    (Layer::Semantic, None)
}

/// "I prefer Chrome" → "you prefer Chrome".
pub fn to_second_person(text: &str) -> String {
    let words: Vec<String> = text
        .split(' ')
        .map(|w| {
            let (core, tail) = w.split_at(w.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '\'').len());
            let lower = core.to_lowercase();
            let swapped = match lower.as_str() {
                "i" => "you",
                "me" => "you",
                "my" => "your",
                "mine" => "yours",
                "myself" => "yourself",
                "i'm" => "you're",
                "i've" => "you've",
                "i'll" => "you'll",
                "i'd" => "you'd",
                "am" => "are",
                _ => return w.to_string(),
            };
            format!("{swapped}{tail}")
        })
        .collect();
    let s = words.join(" ");
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => s,
    }
}

fn search_terms(q: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "what", "who", "whom", "do", "does", "you", "know", "about", "remember", "the", "a", "an", "is", "are", "my", "me", "i", "tell", "anything", "everything", "of", "on", "to", "and", "your",
    ];
    q.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2 && !STOP.contains(w))
        .map(String::from)
        .collect()
}

fn json_escaped(text: &str) -> String {
    let s = serde_json::to_string(text).unwrap_or_default();
    s[1..s.len().saturating_sub(1)].to_string()
}

fn trace_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jsonl")).collect())
        .unwrap_or_default()
}

fn trace_contains(dir: &Path, text: &str) -> bool {
    let needle = json_escaped(text);
    trace_files(dir).iter().any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains(&needle)))
}

/// Replace the text in trace files with a marker. Returns lines changed.
fn scrub_traces(dir: &Path, text: &str) -> Result<usize> {
    let needle = json_escaped(text);
    if needle.len() < 3 {
        return Ok(0);
    }
    let mut changed = 0;
    for f in trace_files(dir) {
        let Ok(s) = std::fs::read_to_string(&f) else { continue };
        if !s.contains(&needle) {
            continue;
        }
        changed += s.lines().filter(|l| l.contains(&needle)).count();
        std::fs::write(&f, s.replace(&needle, "[forgotten]"))?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_and_subjects() {
        assert_eq!(classify("Ravi is my manager"), (Layer::Entity, Some("ravi".into())));
        assert_eq!(classify("My sister is Priya"), (Layer::Entity, Some("sister".into())));
        assert_eq!(classify("My favourite browser is Chrome"), (Layer::Preference, Some("favourite browser".into())));
        assert_eq!(classify("I prefer dark mode"), (Layer::Preference, None));
        assert_eq!(classify("The office wifi is called Asgard"), (Layer::Semantic, None));
    }

    #[test]
    fn speaks_back_in_second_person() {
        assert_eq!(to_second_person("Ravi is my manager"), "Ravi is your manager");
        assert_eq!(to_second_person("I prefer Chrome, it's mine."), "You prefer Chrome, it's yours.");
    }

    #[test]
    fn secrets_are_refused() {
        let m = MemoryStore::open_in_memory().unwrap();
        for s in ["my password is hunter2", "card 4111 1111 1111 1111", "the otp is 4421", "key sk-abcdefghijklmnop"] {
            assert!(m.remember(s, Origin::Said, None).is_err(), "{s}");
        }
        assert!(m.list().unwrap().is_empty());
    }

    #[test]
    fn recall_finds_by_topic_and_updates_by_subject() {
        let m = MemoryStore::open_in_memory().unwrap();
        m.remember("Ravi is my manager", Origin::Said, None).unwrap();
        m.remember("I prefer Chrome", Origin::Said, None).unwrap();
        let hits = m.recall("who is ravi", 5, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].spoken(), "Ravi is your manager");
        let r = m.remember("Ravi was my manager", Origin::Said, None).unwrap();
        assert_eq!(r.replaced.unwrap().text, "Ravi is my manager", "same subject is updated, not duplicated");
        assert_eq!(m.recall("ravi", 5, None).unwrap().len(), 1);
        assert_eq!(m.recall("browsers", 5, None).unwrap().len(), 0);
        assert_eq!(m.recall("chrome", 5, None).unwrap()[0].layer, Layer::Preference);
        // Same text again just confirms it.
        m.remember("I prefer Chrome.", Origin::Said, None).unwrap();
        assert_eq!(m.list().unwrap().len(), 2);
    }

    #[test]
    fn forgetting_removes_it_everywhere_and_is_verified() {
        let dir = std::env::temp_dir().join(format!("loki-mem-{}", loki_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = MemoryStore::open(&dir.join("m.db"), Some(dir.clone())).unwrap();
        let ravi = m.remember("Ravi is my manager", Origin::Said, None).unwrap().memory;
        m.remember("I prefer Chrome", Origin::Said, None).unwrap();
        // A raw-content trace that mentions it.
        std::fs::write(dir.join("t.jsonl"), "{\"content\":\"Ravi is my manager\"}\n{\"content\":\"other\"}\n").unwrap();
        // Warm the cache with it.
        assert_eq!(m.recall("ravi", 5, None).unwrap().len(), 1);
        assert!(m.verify_forgotten(&ravi).is_err());

        let rep = m.forget("ravi").unwrap();
        assert_eq!(rep.removed.len(), 1);
        assert_eq!((rep.index_rows, rep.trace_lines), (1, 1));
        assert!(rep.cache_entries >= 1, "cached copies removed too");
        assert!(rep.verified);
        assert!(m.verify_forgotten(&ravi).is_ok());
        assert!(m.recall("ravi", 5, None).unwrap().is_empty());
        assert_eq!(m.list().unwrap().len(), 1, "the rest is untouched");
        assert!(std::fs::read_to_string(dir.join("t.jsonl")).unwrap().contains("[forgotten]"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn expired_items_disappear() {
        let m = MemoryStore::open_in_memory().unwrap();
        m.remember("The parcel arrives today", Origin::Said, Some(0)).unwrap();
        assert!(m.recall("parcel", 5, None).unwrap().is_empty());
        assert!(m.list().unwrap().is_empty());
    }
}
