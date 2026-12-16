//! `~/.loki/config.toml` (override the folder with `LOKI_HOME`).
//! Secrets never live here: API keys come from the environment / OS vault.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are Loki, a fast, sharp personal AI assistant running on the user's laptop. \
Be firm and decisive when acting, calm and warm when talking. Answer briefly unless asked for detail.";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub llm: LlmConfig,
    pub trace: TraceConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    /// `claude_cli` (dev), `openrouter` (prod) or `fake` (offline tests).
    pub provider: String,
    /// Model for the Claude CLI (e.g. `sonnet`); empty = CLI default.
    pub claude_model: String,
    /// Path or name of the Claude CLI binary.
    pub claude_bin: String,
    /// OpenRouter model id. Key is read from `OPENROUTER_API_KEY`.
    pub openrouter_model: String,
    pub system_prompt: String,
    /// Max seconds without any output from the model before giving up.
    pub idle_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceConfig {
    pub enabled: bool,
    /// Store redacted raw text instead of hashes. Off by default.
    pub raw_content: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { llm: LlmConfig::default(), trace: TraceConfig::default() }
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: "claude_cli".into(),
            claude_model: String::new(),
            claude_bin: "claude".into(),
            openrouter_model: "anthropic/claude-sonnet-5.5".into(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.into(),
            idle_timeout_secs: 120,
        }
    }
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self { enabled: true, raw_content: false }
    }
}

/// Loki's data folder: `$LOKI_HOME` or `~/.loki`.
pub fn loki_home() -> PathBuf {
    if let Some(p) = std::env::var_os("LOKI_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".loki")
}

impl Config {
    pub fn path() -> PathBuf {
        loki_home().join("config.toml")
    }

    pub fn trace_dir() -> PathBuf {
        loki_home().join("traces")
    }

    /// Load the config file, or defaults if it does not exist.
    pub fn load() -> Result<Self> {
        let path = Self::path();
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Write the default config if none exists. Returns the path.
    pub fn init() -> Result<PathBuf> {
        let path = Self::path();
        if !path.exists() {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, toml::to_string_pretty(&Self::default())?)?;
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_fills_defaults() {
        let c: Config = toml::from_str("[llm]\nprovider = \"fake\"\n").unwrap();
        assert_eq!(c.llm.provider, "fake");
        assert_eq!(c.llm.claude_bin, "claude");
        assert!(c.trace.enabled);
        assert!(!c.trace.raw_content);
    }

    #[test]
    fn default_roundtrips() {
        let s = toml::to_string_pretty(&Config::default()).unwrap();
        let c: Config = toml::from_str(&s).unwrap();
        assert_eq!(c.llm.provider, "claude_cli");
    }
}
