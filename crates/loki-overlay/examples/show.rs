//! `cargo run -p loki-overlay --example show`: cycle the orb's states.
fn main() -> anyhow::Result<()> {
    let o = loki_overlay::Overlay::start(Default::default())?;
    for (s, t) in [
        ("idle", None),
        ("listening", Some("open notepad and type hello")),
        ("thinking", None),
        ("acting", Some("Opening Notepad…")),
        ("speaking", Some("Done. I launched Notepad and typed it.")),
        ("confirm", Some("Needs your OK: close Notepad. Say yes.")),
        ("idle", None),
    ] {
        o.state(s, t);
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    o.close();
    Ok(())
}
