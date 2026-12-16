//! One `Provider` trait for every model backend. Everything streams.
//!
//! - `claude_cli`: spawns the Claude Code CLI in print mode (development).
//! - `openrouter`: OpenAI-compatible SSE over HTTPS, one key for any model (production).
//! - `fake`: deterministic offline stream for tests and demos.

mod claude_cli;
mod fake;
mod openrouter;

pub use claude_cli::ClaudeCli;
pub use fake::Fake;
pub use openrouter::OpenRouter;

use anyhow::{bail, Result};
use async_trait::async_trait;
use futures::Stream;
use loki_core::LlmConfig;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: text.into() }
    }
    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: text.into() }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub system: Option<String>,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Delta {
    /// The backend accepted the request; `model` if it reported one.
    Started { model: Option<String> },
    /// A piece of the answer.
    Text(String),
    /// Finished normally.
    Done { usage: Usage },
}

pub type DeltaStream = Pin<Box<dyn Stream<Item = Result<Delta>> + Send>>;

#[async_trait]
pub trait Provider: Send + Sync {
    /// Engine name, e.g. `claude_cli`.
    fn name(&self) -> &str;
    /// Configured model, if any.
    fn model(&self) -> Option<String>;
    async fn stream(&self, req: ChatRequest) -> Result<DeltaStream>;
}

/// Build the provider named in config (or `override_name`).
pub fn from_config(cfg: &LlmConfig, override_name: Option<&str>) -> Result<Box<dyn Provider>> {
    let name = override_name.unwrap_or(&cfg.provider);
    Ok(match name {
        "claude_cli" | "claude" => Box::new(ClaudeCli::new(
            cfg.claude_bin.clone(),
            Some(cfg.claude_model.clone()).filter(|m| !m.is_empty()),
            cfg.idle_timeout_secs,
        )),
        "openrouter" => Box::new(OpenRouter::from_env(cfg.openrouter_model.clone(), cfg.idle_timeout_secs)?),
        "fake" => Box::new(Fake::default()),
        other => bail!("unknown provider '{other}' (use claude_cli, openrouter or fake)"),
    })
}

/// Flatten a conversation into a single prompt (for backends that take one).
pub(crate) fn transcript(messages: &[Message]) -> String {
    if let [only] = messages {
        if only.role == Role::User {
            return only.content.clone();
        }
    }
    let mut out = String::new();
    for m in messages {
        let who = match m.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        out.push_str(&format!("{who}: {}\n\n", m.content));
    }
    out.push_str("Assistant:");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_user_message_is_sent_as_is() {
        assert_eq!(transcript(&[Message::user("hi")]), "hi");
    }

    #[test]
    fn multi_turn_is_flattened() {
        let t = transcript(&[Message::user("a"), Message::assistant("b"), Message::user("c")]);
        assert_eq!(t, "User: a\n\nAssistant: b\n\nUser: c\n\nAssistant:");
    }

    #[test]
    fn unknown_provider_is_an_error() {
        assert!(from_config(&LlmConfig::default(), Some("nope")).is_err());
        assert!(from_config(&LlmConfig::default(), Some("fake")).is_ok());
    }
}
