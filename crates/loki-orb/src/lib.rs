//! The orb's local server.
//!
//! * `GET /?t=TOKEN` serves the orb page (only with the right token).
//! * `GET /ui?token=TOKEN` is the WebSocket.
//!
//! Loki → page: `state`, `caption`, `level`, `task`, `approval`, `approval_done`.
//! Page → Loki: `{type:"approve", nonce, answer:"yes"|"no"}`, `{type:"stop"}`,
//! `{type:"say", text}`.
//!
//! Binds to 127.0.0.1 only. The token is random per run, and requests
//! whose Host isn't the loopback address are refused (blocks DNS rebinding).

use anyhow::Result;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

const PAGE: &str = include_str!("../../../ui/loki-orb.html");

/// What the page asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Approve { nonce: String, yes: bool },
    Stop,
    Say(String),
}

impl ClientMsg {
    pub fn parse(raw: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(raw).ok()?;
        match v.get("type")?.as_str()? {
            "approve" => Some(Self::Approve {
                nonce: v.get("nonce")?.as_str()?.to_string(),
                yes: v.get("answer")?.as_str()? == "yes",
            }),
            "stop" => Some(Self::Stop),
            "say" => {
                let t = v.get("text")?.as_str()?.trim();
                (!t.is_empty() && t.len() <= 2000).then(|| Self::Say(t.to_string()))
            }
            _ => None,
        }
    }
}

#[derive(Clone)]
struct Shared {
    token: String,
    host: String,
    out: broadcast::Sender<String>,
    inbox: mpsc::UnboundedSender<ClientMsg>,
    /// Latest state/task/approval, replayed to a page that (re)connects.
    sticky: Arc<Mutex<HashMap<&'static str, String>>>,
}

/// Send events to every open orb page.
#[derive(Clone)]
pub struct Orb {
    shared: Shared,
    pub url: String,
}

impl Orb {
    /// Start on 127.0.0.1:`port` (0 = any free port).
    pub async fn start(port: u16) -> Result<(Self, mpsc::UnboundedReceiver<ClientMsg>)> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let addr = listener.local_addr()?;
        let (out, _) = broadcast::channel(256);
        let (inbox, rx) = mpsc::unbounded_channel();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let shared = Shared { token: token.clone(), host: addr.to_string(), out, inbox, sticky: Default::default() };
        let app = Router::new().route("/", get(page)).route("/ui", get(ws)).with_state(shared.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((Self { shared, url: format!("http://{addr}/?t={token}") }, rx))
    }

    fn emit(&self, sticky: Option<&'static str>, v: Value) {
        let s = v.to_string();
        if let Some(k) = sticky {
            self.shared.sticky.lock().unwrap().insert(k, s.clone());
        }
        let _ = self.shared.out.send(s);
    }

    /// idle · listening · thinking · acting · speaking · confirm · error
    pub fn state(&self, state: &str, text: Option<&str>) {
        let mut v = json!({ "type": "state", "state": state });
        if let Some(t) = text {
            v["text"] = json!(t);
        }
        self.emit(Some("state"), v);
    }

    pub fn caption(&self, text: &str) {
        self.emit(None, json!({ "type": "caption", "text": text }));
    }

    /// Mic level 0..1, or `None` to let the orb animate on its own.
    pub fn level(&self, value: Option<f32>) {
        self.emit(None, json!({ "type": "level", "value": value }));
    }

    /// Task progress: `steps` = [{label, status}] with status
    /// pending|running|done|unverified|failed|skipped|waiting.
    pub fn task(&self, title: &str, steps: Value, done: bool) {
        self.emit(Some("task"), json!({ "type": "task", "title": title, "steps": steps, "done": done }));
    }

    pub fn approval(&self, nonce: &str, preview: &str, risk: &str, expires_in_s: u64) {
        self.emit(Some("approval"), json!({ "type": "approval", "nonce": nonce, "preview": preview, "risk": risk, "expires_in": expires_in_s }));
    }

    pub fn approval_done(&self, nonce: &str, yes: bool) {
        self.shared.sticky.lock().unwrap().remove("approval");
        self.emit(None, json!({ "type": "approval_done", "nonce": nonce, "answer": if yes { "yes" } else { "no" } }));
    }

    pub fn clients(&self) -> usize {
        self.shared.out.receiver_count()
    }
}

fn host_ok(s: &Shared, headers: &HeaderMap) -> bool {
    headers.get("host").and_then(|h| h.to_str().ok()).is_some_and(|h| h == s.host || h == s.host.replace("127.0.0.1", "localhost"))
}

async fn page(State(s): State<Shared>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if !host_ok(&s, &headers) || q.get("t") != Some(&s.token) {
        return (StatusCode::FORBIDDEN, "Open the link Loki printed when it started.").into_response();
    }
    Html(PAGE).into_response()
}

async fn ws(State(s): State<Shared>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, up: Result<WebSocketUpgrade, WebSocketUpgradeRejection>) -> Response {
    // Token check first, so a wrong token never learns anything else.
    if !host_ok(&s, &headers) || q.get("token") != Some(&s.token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match up {
        Ok(up) => up.on_upgrade(move |sock| client(s, sock)),
        Err(e) => e.into_response(),
    }
}

async fn client(s: Shared, sock: WebSocket) {
    let (mut tx, mut rx) = sock.split();
    let mut events = s.out.subscribe();
    let replay: Vec<String> = {
        let st = s.sticky.lock().unwrap();
        ["state", "task", "approval"].iter().filter_map(|k| st.get(k).cloned()).collect()
    };
    for m in replay {
        if tx.send(Message::Text(m.into())).await.is_err() {
            return;
        }
    }
    let send = async {
        loop {
            match events.recv().await {
                Ok(m) => {
                    if tx.send(Message::Text(m.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    };
    let recv = async {
        while let Some(Ok(m)) = rx.next().await {
            if let Message::Text(t) = m {
                if let Some(c) = ClientMsg::parse(t.as_str()) {
                    let _ = s.inbox.send(c);
                }
            }
        }
    };
    tokio::select! { _ = send => {}, _ = recv => {} }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_client_messages_strictly() {
        assert_eq!(ClientMsg::parse(r#"{"type":"approve","nonce":"n1","answer":"yes"}"#), Some(ClientMsg::Approve { nonce: "n1".into(), yes: true }));
        assert_eq!(ClientMsg::parse(r#"{"type":"approve","nonce":"n1","answer":"YES!"}"#), Some(ClientMsg::Approve { nonce: "n1".into(), yes: false }));
        assert_eq!(ClientMsg::parse(r#"{"type":"stop"}"#), Some(ClientMsg::Stop));
        assert_eq!(ClientMsg::parse(r#"{"type":"say","text":"  open notepad "}"#), Some(ClientMsg::Say("open notepad".into())));
        assert_eq!(ClientMsg::parse(r#"{"type":"say","text":"   "}"#), None);
        assert_eq!(ClientMsg::parse(r#"{"type":"shell","cmd":"x"}"#), None);
        assert_eq!(ClientMsg::parse("not json"), None);
    }

    async fn get(addr: &str, path: &str, host: &str) -> String {
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut s = String::new();
        c.read_to_string(&mut s).await.unwrap();
        s
    }

    #[tokio::test]
    async fn page_needs_token_and_loopback_host() {
        let (orb, _rx) = Orb::start(0).await.unwrap();
        let addr = orb.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let token = orb.url.split("t=").nth(1).unwrap().to_string();
        assert!(get(&addr, &format!("/?t={token}"), &addr).await.starts_with("HTTP/1.1 200"));
        assert!(get(&addr, "/?t=wrong", &addr).await.starts_with("HTTP/1.1 403"));
        assert!(get(&addr, &format!("/?t={token}"), "evil.example.com").await.starts_with("HTTP/1.1 403"), "DNS rebinding blocked");
        assert!(get(&addr, "/ui?token=wrong", &addr).await.starts_with("HTTP/1.1 403"));
    }
}
