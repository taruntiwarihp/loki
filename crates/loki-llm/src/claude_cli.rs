//! Development backend: the Claude Code CLI in print mode.
//!
//! Runs `claude -p --output-format stream-json --include-partial-messages`
//! with no tools, no MCP servers and no saved session, feeds the prompt on
//! stdin, and turns the JSON lines into `Delta`s.

use crate::{transcript, ChatRequest, Delta, DeltaStream, Provider, Usage};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio_stream::wrappers::ReceiverStream;

pub struct ClaudeCli {
    bin: String,
    model: Option<String>,
    idle_timeout: Duration,
}

impl ClaudeCli {
    pub fn new(bin: String, model: Option<String>, idle_timeout_secs: u64) -> Self {
        Self { bin, model, idle_timeout: Duration::from_secs(idle_timeout_secs.max(1)) }
    }

    fn command(&self, system: Option<&str>) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--tools",
            "",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--disable-slash-commands",
        ]);
        if let Some(s) = system {
            cmd.args(["--system-prompt", s]);
        }
        if let Some(m) = &self.model {
            cmd.args(["--model", m]);
        }
        // Run outside any project so no project CLAUDE.md / settings leak in.
        cmd.current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }
}

#[async_trait]
impl Provider for ClaudeCli {
    fn name(&self) -> &str {
        "claude_cli"
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    async fn stream(&self, req: ChatRequest) -> Result<DeltaStream> {
        let prompt = transcript(&req.messages);
        let mut child = self
            .command(req.system.as_deref())
            .spawn()
            .with_context(|| format!("starting '{}' (is the Claude CLI installed and on PATH?)", self.bin))?;

        let mut stdin = child.stdin.take().context("claude stdin")?;
        stdin.write_all(prompt.as_bytes()).await?;
        drop(stdin); // EOF → CLI starts

        let stdout = child.stdout.take().context("claude stdout")?;
        let mut stderr = child.stderr.take().context("claude stderr")?;
        // Drain stderr concurrently so a chatty CLI can never block on a full pipe.
        let stderr_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s).await;
            s
        });
        let idle = self.idle_timeout;
        let (tx, rx) = tokio::sync::mpsc::channel(64);

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut state = ParseState::default();
            loop {
                let next = match tokio::time::timeout(idle, lines.next_line()).await {
                    Ok(r) => r,
                    Err(_) => {
                        let _ = tx.send(Err(anyhow!("Claude CLI sent nothing for {}s", idle.as_secs()))).await;
                        let _ = child.kill().await;
                        return;
                    }
                };
                match next {
                    Ok(Some(line)) => {
                        for item in parse_line(&line, &mut state) {
                            if tx.send(item).await.is_err() {
                                let _ = child.kill().await;
                                return; // receiver dropped
                            }
                        }
                        if state.finished {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Err(anyhow!("reading Claude CLI output: {e}"))).await;
                        break;
                    }
                }
            }
            let status = child.wait().await;
            let err = stderr_task.await.unwrap_or_default();
            if !state.finished {
                let code = status.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
                let detail = err.trim();
                let detail = if detail.is_empty() { "no output" } else { detail };
                let _ = tx.send(Err(anyhow!("Claude CLI ended without a result ({code}): {}", first_chars(detail, 400)))).await;
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

#[derive(Default)]
pub(crate) struct ParseState {
    started: bool,
    saw_partial_text: bool,
    pub(crate) finished: bool,
}

/// Turn one stream-json line into zero or more deltas.
pub(crate) fn parse_line(line: &str, st: &mut ParseState) -> Vec<Result<Delta>> {
    let line = line.trim();
    if line.is_empty() {
        return vec![];
    }
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return vec![], // banners / non-JSON noise
    };
    let mut out = Vec::new();
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" && !st.started => {
            st.started = true;
            out.push(Ok(Delta::Started { model: v["model"].as_str().map(String::from) }));
        }
        Some("stream_event") => {
            let ev = &v["event"];
            if ev["type"] == "content_block_delta" && ev["delta"]["type"] == "text_delta" {
                if let Some(t) = ev["delta"]["text"].as_str() {
                    st.saw_partial_text = true;
                    out.push(Ok(Delta::Text(t.to_string())));
                }
            }
        }
        // Full message: only used when partial chunks were not streamed.
        // "<synthetic>" messages are CLI notices (errors); the result line reports those.
        Some("assistant") if !st.saw_partial_text && v["message"]["model"] != "<synthetic>" => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                let text: String = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
                if !text.is_empty() {
                    st.saw_partial_text = true;
                    out.push(Ok(Delta::Text(text)));
                }
            }
        }
        Some("result") => {
            st.finished = true;
            if v["is_error"].as_bool().unwrap_or(false) || v["subtype"] != "success" {
                let msg = v["result"].as_str().unwrap_or("unknown error");
                out.push(Err(anyhow!("Claude CLI: {}", first_chars(msg, 400))));
            } else {
                let u = &v["usage"];
                out.push(Ok(Delta::Done {
                    usage: Usage {
                        input_tokens: u["input_tokens"].as_u64(),
                        output_tokens: u["output_tokens"].as_u64(),
                        cost_usd: v["total_cost_usd"].as_f64(),
                    },
                }));
            }
        }
        _ => {}
    }
    out
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Result<Delta>> {
        let mut st = ParseState::default();
        lines.iter().flat_map(|l| parse_line(l, &mut st)).collect()
    }

    #[test]
    fn streams_partial_text_and_done() {
        let out = run(&[
            r#"{"type":"system","subtype":"init","model":"claude-opus-5-5"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"lo"}}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Hello"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello","total_cost_usd":0.01,"usage":{"input_tokens":5,"output_tokens":2}}"#,
        ]);
        let ok: Vec<Delta> = out.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(
            ok,
            vec![
                Delta::Started { model: Some("claude-opus-5-5".into()) },
                Delta::Text("Hel".into()),
                Delta::Text("lo".into()),
                Delta::Done { usage: Usage { input_tokens: Some(5), output_tokens: Some(2), cost_usd: Some(0.01) } },
            ]
        );
    }

    #[test]
    fn falls_back_to_full_message_without_partials() {
        let out = run(&[r#"{"type":"assistant","message":{"model":"m","content":[{"type":"text","text":"Hi"}]}}"#]);
        assert_eq!(out[0].as_ref().unwrap(), &Delta::Text("Hi".into()));
    }

    #[test]
    fn cli_errors_become_err_not_text() {
        let out = run(&[
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"Claude Code can't use your subscription"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude Code can't use your subscription"}"#,
        ]);
        assert_eq!(out.len(), 1);
        assert!(out[0].as_ref().unwrap_err().to_string().contains("subscription"));
    }

    #[test]
    fn ignores_noise() {
        assert!(run(&["", "not json", r#"{"type":"system","subtype":"status"}"#]).is_empty());
    }
}
