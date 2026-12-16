//! Phase 1 "done when": kill the real `loki` process mid-task and prove
//! there are no duplicate side effects, and that failures replay.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn home() -> PathBuf {
    let d = std::env::temp_dir().join(format!("loki-cli-test-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

fn loki(home: &Path, args: &[&str], crash: Option<&str>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_loki"));
    c.args(args).env("LOKI_HOME", home).env_remove("LOKI_SIM_CRASH");
    if let Some(at) = crash {
        c.env("LOKI_SIM_CRASH", at);
    }
    c.output().expect("run loki")
}

fn outbox_len(home: &Path) -> usize {
    std::fs::read_to_string(home.join("sim").join("outbox.jsonl")).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0)
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn killed_after_send_resumes_without_double_send() {
    let h = home();
    let crashed = loki(&h, &["task", "demo", "--approve", "yes"], Some("after_send"));
    assert_eq!(crashed.status.code(), Some(86), "process should die mid-task: {}", text(&crashed));
    assert_eq!(outbox_len(&h), 1, "the message went out before the crash");

    let resumed = loki(&h, &["task", "resume", "--approve", "yes"], None);
    assert!(resumed.status.success(), "{}", text(&resumed));
    assert!(text(&resumed).contains("completed"), "{}", text(&resumed));
    assert_eq!(outbox_len(&h), 1, "resume must not send again");
}

#[test]
fn killed_before_send_resumes_and_sends_exactly_once() {
    let h = home();
    let crashed = loki(&h, &["task", "demo", "--approve", "yes"], Some("before_send"));
    assert_eq!(crashed.status.code(), Some(86));
    assert_eq!(outbox_len(&h), 0);

    let resumed = loki(&h, &["task", "resume", "--approve", "yes"], None);
    assert!(resumed.status.success(), "{}", text(&resumed));
    assert_eq!(outbox_len(&h), 1);

    // Resuming again is a no-op.
    let again = loki(&h, &["task", "resume", "--approve", "yes"], None);
    assert!(text(&again).contains("nothing to resume"), "{}", text(&again));
    assert_eq!(outbox_len(&h), 1);
}

#[test]
fn declined_run_sends_nothing_and_replays_from_its_trace() {
    let h = home();
    let run = loki(&h, &["task", "demo", "--approve", "no"], None);
    assert!(run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("partially_completed"), "{}", text(&run));
    assert_eq!(outbox_len(&h), 0);

    let replay = loki(&h, &["trace", "replay", "last"], None);
    assert!(replay.status.success(), "{}", text(&replay));
    assert!(text(&replay).contains("REPRODUCED"), "{}", text(&replay));
    assert_eq!(outbox_len(&h), 0, "replay has no side effects");
}
