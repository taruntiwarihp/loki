//! Live check of the hands on this machine:
//! `cargo run -p loki-hands --example smoke` (opens Notepad, types, reads, closes).
use loki_hands::register_all;
use loki_registry::{ExecCtx, Registry};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut reg = Registry::new();
    register_all(&mut reg)?;
    let ctx = ExecCtx { task_id: "smoke".into(), step_id: "s".into(), idempotency_key: "k".into(), attempt: 1 };
    let steps = [
        ("app.open", json!({ "app": "notepad" })),
        ("keyboard.type", json!({ "text": "Hello from Loki.\nHands check.", "window": "Notepad" })),
        ("screen.read", json!({ "window": "Notepad" })),
        ("screen.ocr", json!({ "window": "Notepad" })),
    ];
    for (cap, args) in steps {
        let c = reg.get(cap).unwrap();
        let t = std::time::Instant::now();
        let o = c.execute(&ctx, &args).await;
        let s: String = o.summary.replace('\r', "\n").lines().take(6).collect::<Vec<_>>().join(" | ");
        println!("{cap:<14} {:?} {:>5} ms  {s}", o.state, t.elapsed().as_millis());
    }
    Ok(())
}
