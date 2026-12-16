use crate::{ChatRequest, Delta, DeltaStream, Provider, Usage};
use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;

/// Offline provider: streams a fixed reply word by word.
pub struct Fake {
    pub reply: String,
    pub delay: Duration,
}

impl Default for Fake {
    fn default() -> Self {
        Self { reply: "Hello. I'm Loki, online and listening.".into(), delay: Duration::from_millis(25) }
    }
}

#[async_trait]
impl Provider for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    fn model(&self) -> Option<String> {
        Some("fake-1".into())
    }

    async fn stream(&self, req: ChatRequest) -> Result<DeltaStream> {
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let reply = self.reply.clone();
        let delay = self.delay;
        let input_words: u64 = req.messages.iter().map(|m| m.content.split_whitespace().count() as u64).sum();
        tokio::spawn(async move {
            let _ = tx.send(Ok(Delta::Started { model: Some("fake-1".into()) })).await;
            let words: Vec<&str> = reply.split_inclusive(' ').collect();
            for w in &words {
                tokio::time::sleep(delay).await;
                if tx.send(Ok(Delta::Text(w.to_string()))).await.is_err() {
                    return;
                }
            }
            let usage = Usage { input_tokens: Some(input_words), output_tokens: Some(words.len() as u64), cost_usd: Some(0.0) };
            let _ = tx.send(Ok(Delta::Done { usage })).await;
        });
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Message;
    use futures::StreamExt;

    #[tokio::test]
    async fn streams_reply_then_done() {
        let p = Fake { reply: "a b c".into(), delay: Duration::ZERO };
        let req = ChatRequest { system: None, messages: vec![Message::user("hi there")] };
        let items: Vec<Delta> = p.stream(req).await.unwrap().map(|d| d.unwrap()).collect().await;
        assert!(matches!(items[0], Delta::Started { .. }));
        let text: String = items.iter().filter_map(|d| if let Delta::Text(t) = d { Some(t.as_str()) } else { None }).collect();
        assert_eq!(text, "a b c");
        assert!(matches!(items.last(), Some(Delta::Done { usage }) if usage.input_tokens == Some(2)));
    }
}
