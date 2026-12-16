//! Production backend: OpenRouter's OpenAI-compatible chat API over SSE.
//! One key (`OPENROUTER_API_KEY`), any model.

use crate::{ChatRequest, Delta, DeltaStream, Provider, Role, Usage};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;

const URL: &str = "https://openrouter.ai/api/v1/chat/completions";

pub struct OpenRouter {
    key: String,
    model: String,
    idle_timeout: Duration,
    http: reqwest::Client,
}

impl OpenRouter {
    pub fn from_env(model: String, idle_timeout_secs: u64) -> Result<Self> {
        let key = std::env::var("OPENROUTER_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .context("OPENROUTER_API_KEY is not set")?;
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build()?;
        Ok(Self { key, model, idle_timeout: Duration::from_secs(idle_timeout_secs.max(1)), http })
    }

    fn body(&self, req: &ChatRequest) -> Value {
        let mut msgs = Vec::new();
        if let Some(s) = &req.system {
            msgs.push(json!({ "role": "system", "content": s }));
        }
        for m in &req.messages {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            msgs.push(json!({ "role": role, "content": m.content }));
        }
        json!({ "model": self.model, "stream": true, "messages": msgs, "usage": { "include": true } })
    }
}

#[async_trait]
impl Provider for OpenRouter {
    fn name(&self) -> &str {
        "openrouter"
    }

    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }

    async fn stream(&self, req: ChatRequest) -> Result<DeltaStream> {
        let resp = self
            .http
            .post(URL)
            .bearer_auth(&self.key)
            .header("X-Title", "Loki")
            .json(&self.body(&req))
            .send()
            .await
            .context("calling OpenRouter")?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("OpenRouter HTTP {status}: {}", text.chars().take(400).collect::<String>());
        }

        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let idle = self.idle_timeout;
        let model = self.model.clone();
        let mut bytes = resp.bytes_stream();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Delta::Started { model: Some(model) })).await;
            let mut buf = String::new();
            let mut st = SseState::default();
            loop {
                let chunk = match tokio::time::timeout(idle, bytes.next()).await {
                    Err(_) => {
                        let _ = tx.send(Err(anyhow!("OpenRouter sent nothing for {}s", idle.as_secs()))).await;
                        return;
                    }
                    Ok(None) => break,
                    Ok(Some(Err(e))) => {
                        let _ = tx.send(Err(anyhow!("OpenRouter stream: {e}"))).await;
                        return;
                    }
                    Ok(Some(Ok(c))) => c,
                };
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(pos) = buf.find('\n') {
                    let line: String = buf.drain(..=pos).collect();
                    for item in parse_sse_line(&line, &mut st) {
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    }
                    if st.done {
                        return;
                    }
                }
            }
            if !st.done {
                let _ = tx.send(Ok(Delta::Done { usage: st.usage.take().unwrap_or_default() })).await;
            }
        });
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

#[derive(Default)]
pub(crate) struct SseState {
    usage: Option<Usage>,
    pub(crate) done: bool,
}

pub(crate) fn parse_sse_line(line: &str, st: &mut SseState) -> Vec<Result<Delta>> {
    let line = line.trim();
    let Some(data) = line.strip_prefix("data:") else { return vec![] }; // comments / keep-alives
    let data = data.trim();
    if data == "[DONE]" {
        st.done = true;
        return vec![Ok(Delta::Done { usage: st.usage.take().unwrap_or_default() })];
    }
    let Ok(v) = serde_json::from_str::<Value>(data) else { return vec![] };
    if let Some(msg) = v["error"]["message"].as_str() {
        st.done = true;
        return vec![Err(anyhow!("OpenRouter: {msg}"))];
    }
    let mut out = Vec::new();
    if let Some(t) = v["choices"][0]["delta"]["content"].as_str() {
        if !t.is_empty() {
            out.push(Ok(Delta::Text(t.to_string())));
        }
    }
    if v["usage"].is_object() {
        st.usage = Some(Usage {
            input_tokens: v["usage"]["prompt_tokens"].as_u64(),
            output_tokens: v["usage"]["completion_tokens"].as_u64(),
            cost_usd: v["usage"]["cost"].as_f64(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_usage_and_done() {
        let mut st = SseState::default();
        let mut out = vec![];
        for l in [
            ": OPENROUTER PROCESSING",
            r#"data: {"choices":[{"delta":{"content":"Hi"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":""}}],"usage":{"prompt_tokens":4,"completion_tokens":1,"cost":0.0001}}"#,
            "data: [DONE]",
        ] {
            out.extend(parse_sse_line(l, &mut st));
        }
        let ok: Vec<Delta> = out.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(ok[0], Delta::Text("Hi".into()));
        assert_eq!(ok[1], Delta::Done { usage: Usage { input_tokens: Some(4), output_tokens: Some(1), cost_usd: Some(0.0001) } });
        assert!(st.done);
    }

    #[test]
    fn surfaces_stream_errors() {
        let mut st = SseState::default();
        let out = parse_sse_line(r#"data: {"error":{"message":"rate limited"}}"#, &mut st);
        assert!(out[0].as_ref().unwrap_err().to_string().contains("rate limited"));
    }
}
