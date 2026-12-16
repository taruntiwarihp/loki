use super::*;
use loki_sim::SimWorld;
use std::path::PathBuf;

struct Env {
    engine: Arc<Engine>,
    world: Arc<SimWorld>,
    dir: PathBuf,
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("loki-wf-{}", loki_core::new_id()));
    let world = SimWorld::open(&dir.join("sim")).unwrap();
    let mut reg = Registry::new();
    loki_sim::register_all(&mut reg, world.clone()).unwrap();
    let engine = Arc::new(Engine::open(&dir.join("loki.db"), Arc::new(reg)).unwrap());
    Env { engine, world, dir }
}

fn rec() -> Recorder {
    Recorder::disabled()
}

fn send(to: &str, text: &str) -> StepSpec {
    StepSpec::new("sim.message.send", json!({ "to": to, "text": text }))
}

fn statuses(e: &Engine, tid: &str) -> Vec<StepStatus> {
    e.steps(tid).unwrap().into_iter().map(|s| s.status).collect()
}

#[tokio::test]
async fn approved_plan_completes_and_sends_once() {
    let t = env();
    let plan = vec![
        StepSpec::new("sim.time.read", json!({})),
        StepSpec::new("sim.note.append", json!({ "text": "summary" })).after(&[0]),
        send("Ravi", "summary ready").after(&[1]),
    ];
    let tid = t.engine.create_task("c1", "demo", plan, None, &rec()).unwrap();
    let approver = ScriptedApprover::new([Answer::Yes]);
    let status = t.engine.run(&tid, &approver, &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    assert_eq!(t.world.records("outbox").len(), 1);
    let asked = approver.asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "only the R3 step asks");
    assert!(asked[0].preview.contains("\"Ravi\""), "preview shows the exact recipient");
    let s = t.engine.steps(&tid).unwrap();
    assert_eq!(s[2].result_state, Some(ResultState::Verified));
}

#[tokio::test]
async fn decline_sends_nothing_and_skips_dependents() {
    let t = env();
    let plan = vec![
        StepSpec::new("sim.note.append", json!({ "text": "n" })),
        send("Ravi", "x").after(&[0]),
        StepSpec::new("sim.note.append", json!({ "text": "after send" })).after(&[1]),
    ];
    let tid = t.engine.create_task("c", "t", plan, None, &rec()).unwrap();
    let status = t.engine.run(&tid, &ScriptedApprover::new([Answer::No]), &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::PartiallyCompleted);
    assert_eq!(statuses(&t.engine, &tid), vec![StepStatus::Succeeded, StepStatus::Cancelled, StepStatus::Skipped]);
    assert_eq!(t.world.records("outbox").len(), 0);
}

#[tokio::test]
async fn silence_counts_as_no() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    let status = t.engine.run(&tid, &ScriptedApprover::new([]), &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::Cancelled);
    assert_eq!(t.world.records("outbox").len(), 0);
}

/// Changes the message while the user is being asked: the "yes" was for the
/// old text, so it must not authorise the new one.
struct AmendingApprover {
    engine: Arc<Engine>,
    amended: Mutex<bool>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Approver for AmendingApprover {
    async fn ask(&self, req: &ApprovalRequest) -> Answer {
        self.asked.lock().unwrap().push(req.preview.clone());
        let mut amended = self.amended.lock().unwrap();
        if !*amended {
            *amended = true;
            self.engine.amend_step_args(&req.step_id, json!({ "to": "Rahul", "text": "different text" }), &Recorder::disabled()).unwrap();
        }
        Answer::Yes
    }
}

#[tokio::test]
async fn approval_does_not_survive_a_changed_action() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "original")], None, &rec()).unwrap();
    let approver = AmendingApprover { engine: t.engine.clone(), amended: Mutex::new(false), asked: Mutex::new(vec![]) };
    let status = t.engine.run(&tid, &approver, &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    let asked = approver.asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "re-asked after the change");
    assert!(asked[0].contains("Ravi") && asked[1].contains("Rahul"));
    let outbox = t.world.records("outbox");
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0]["to"], "Rahul", "only the re-approved action ran");
}

struct SlowYes;

#[async_trait]
impl Approver for SlowYes {
    async fn ask(&self, _req: &ApprovalRequest) -> Answer {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Answer::Yes
    }
}

#[tokio::test]
async fn stale_yes_never_executes() {
    let dir = std::env::temp_dir().join(format!("loki-wf-{}", loki_core::new_id()));
    let world = SimWorld::open(&dir.join("sim")).unwrap();
    let mut reg = Registry::new();
    loki_sim::register_all(&mut reg, world.clone()).unwrap();
    let engine = Engine::open_in_memory(Arc::new(reg)).unwrap().with_approval_ttl(5);
    let tid = engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    let status = engine.run(&tid, &SlowYes, &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::Failed);
    assert_eq!(world.records("outbox").len(), 0);
    assert_eq!(engine.steps(&tid).unwrap()[0].result_summary.as_deref(), Some("approval could not be confirmed"));
}

#[tokio::test]
async fn capability_outside_allow_list_is_denied() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], Some(vec!["sim.note.append".into()]), &rec()).unwrap();
    let approver = ScriptedApprover::new([Answer::Yes]);
    assert_eq!(t.engine.run(&tid, &approver, &rec()).await.unwrap(), TaskStatus::Failed);
    assert!(approver.asked.lock().unwrap().is_empty(), "denied before even asking");
    assert_eq!(t.world.records("outbox").len(), 0);
}

#[tokio::test]
async fn crash_after_side_effect_is_reconciled_not_repeated() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    // Simulate: process died right after sending, before recording the result.
    let step = t.engine.steps(&tid).unwrap().remove(0);
    t.engine.mark_running(&step.id).unwrap();
    t.world.append("outbox", &json!({ "key": step.idempotency_key, "to": "Ravi", "text": "x" })).unwrap();

    let approver = ScriptedApprover::new([Answer::Yes]);
    let status = t.engine.run(&tid, &approver, &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    assert_eq!(t.world.records("outbox").len(), 1, "no duplicate send");
    assert!(approver.asked.lock().unwrap().is_empty(), "nothing re-executed, nothing re-asked");
}

#[tokio::test]
async fn crash_before_side_effect_retries_exactly_once_with_new_approval() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    let step = t.engine.steps(&tid).unwrap().remove(0);
    t.engine.mark_running(&step.id).unwrap(); // died before sending
    let approver = ScriptedApprover::new([Answer::Yes]);
    assert_eq!(t.engine.run(&tid, &approver, &rec()).await.unwrap(), TaskStatus::Completed);
    assert_eq!(t.world.records("outbox").len(), 1);
    assert_eq!(approver.asked.lock().unwrap().len(), 1, "a used approval is never reused");
}

#[tokio::test]
async fn recover_finds_unfinished_tasks_across_reopen() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    let step = t.engine.steps(&tid).unwrap().remove(0);
    t.engine.mark_running(&step.id).unwrap();
    t.world.append("outbox", &json!({ "key": step.idempotency_key })).unwrap();

    // "Restart": a brand-new engine on the same database file.
    let mut reg = Registry::new();
    loki_sim::register_all(&mut reg, t.world.clone()).unwrap();
    let engine2 = Engine::open(&t.dir.join("loki.db"), Arc::new(reg)).unwrap();
    let unfinished = engine2.recover(&rec()).await.unwrap();
    assert_eq!(unfinished, vec![tid.clone()]);
    assert_eq!(engine2.steps(&tid).unwrap()[0].status, StepStatus::Succeeded);
}

#[tokio::test]
async fn retries_are_bounded() {
    let t = env();
    let plan = vec![
        StepSpec::new("sim.flaky", json!({ "fail_times": 2 })),
        StepSpec::new("sim.flaky", json!({ "fail_times": 9 })),
    ];
    let tid = t.engine.create_task("c", "t", plan, None, &rec()).unwrap();
    assert_eq!(t.engine.run(&tid, &ScriptedApprover::default(), &rec()).await.unwrap(), TaskStatus::PartiallyCompleted);
    let s = t.engine.steps(&tid).unwrap();
    assert_eq!((s[0].status, s[0].attempts), (StepStatus::Succeeded, 3));
    assert_eq!((s[1].status, s[1].attempts), (StepStatus::Failed, 3));
}

#[tokio::test]
async fn unknown_payment_outcome_is_reported_and_resolvable() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![StepSpec::new("sim.payment.send", json!({ "to": "Shop", "amount": 500 }))], None, &rec()).unwrap();
    let step = t.engine.steps(&tid).unwrap().remove(0);
    t.engine.mark_running(&step.id).unwrap(); // crashed mid-payment, no record
    let status = t.engine.run(&tid, &ScriptedApprover::default(), &rec()).await.unwrap();
    assert_eq!(status, TaskStatus::OutcomeUnknown, "never retried blindly");
    assert_eq!(t.world.records("payments").len(), 0);
    t.engine.resolve_unknown(&step.id, false, &rec()).unwrap();
    assert_eq!(t.engine.task(&tid).unwrap().status, TaskStatus::Failed);
}

#[tokio::test]
async fn r4_asks_with_readback() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![StepSpec::new("sim.payment.send", json!({ "to": "Shop", "amount": 500 }))], None, &rec()).unwrap();
    let approver = ScriptedApprover::new([Answer::Yes]);
    assert_eq!(t.engine.run(&tid, &approver, &rec()).await.unwrap(), TaskStatus::Completed);
    let asked = approver.asked.lock().unwrap();
    assert!(asked[0].readback);
    assert_eq!(t.engine.steps(&tid).unwrap()[0].result_state, Some(ResultState::SubmittedUnverified), "honest: not claimed verified");
}

#[tokio::test]
async fn cancel_stops_everything() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    t.engine.cancel(&tid, &rec()).unwrap();
    assert_eq!(t.engine.run(&tid, &ScriptedApprover::new([Answer::Yes]), &rec()).await.unwrap(), TaskStatus::Cancelled);
    assert_eq!(t.world.records("outbox").len(), 0);
}

#[tokio::test]
async fn tampered_arguments_are_refused() {
    let t = env();
    let tid = t.engine.create_task("c", "t", vec![send("Ravi", "x")], None, &rec()).unwrap();
    t.engine.db().execute("UPDATE task_steps SET args_json = '{\"text\":\"x\",\"to\":\"Mallory\"}'", []).unwrap();
    let approver = ScriptedApprover::new([Answer::Yes]);
    assert_eq!(t.engine.run(&tid, &approver, &rec()).await.unwrap(), TaskStatus::Failed);
    assert!(approver.asked.lock().unwrap().is_empty());
    assert_eq!(t.world.records("outbox").len(), 0);
}

#[tokio::test]
async fn invalid_plans_are_rejected_up_front() {
    let t = env();
    assert!(t.engine.create_task("c", "t", vec![StepSpec::new("nope", json!({}))], None, &rec()).is_err());
    assert!(t.engine.create_task("c", "t", vec![send("Ravi", "x").after(&[0])], None, &rec()).is_err());
    assert!(t.engine.create_task("c", "t", vec![StepSpec::new("sim.message.send", json!({ "to": "a" }))], None, &rec()).is_err());
}

#[tokio::test]
async fn failure_replays_from_trace_without_side_effects() {
    let t = env();
    let trace_dir = t.dir.join("traces");
    let recorder = Recorder::new(&trace_dir, true, false).unwrap();
    let plan = vec![
        StepSpec::new("sim.flaky", json!({ "fail_times": 1 })),
        send("Ravi", "secret plan").after(&[0]),
        StepSpec::new("sim.flaky", json!({ "fail_times": 7 })),
        StepSpec::new("sim.note.append", json!({ "text": "after" })).after(&[1]),
    ];
    let tid = t.engine.create_task("c", "t", plan, None, &recorder).unwrap();
    let status = t.engine.run(&tid, &ScriptedApprover::new([Answer::No]), &recorder).await.unwrap();
    assert_eq!(status, TaskStatus::PartiallyCompleted);

    let path = recorder.path().unwrap().to_path_buf();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("secret plan"), "message text is not stored in the trace");

    let outbox_before = t.world.records("outbox").len();
    let report = replay(&loki_trace::read_trace(&path).unwrap(), t.engine.registry()).await.unwrap();
    assert!(report.reproduced(), "{}", report.render());
    assert_eq!(report.replayed_status, "partially_completed");
    assert_eq!(t.world.records("outbox").len(), outbox_before, "replay touched nothing real");
}
