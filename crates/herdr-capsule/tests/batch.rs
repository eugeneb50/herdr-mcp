//! A batch end to end through the library, as herdr-mcp's mail tools use it:
//! send, deliver, reply (one honest, one fabricated), verify on the
//! operator's side, redo the rejected task, and hand on accepted reports.

#![allow(clippy::unwrap_used)]

use herdr_capsule::batch::{self, TaskSpec};
use herdr_capsule::{CapsuleConfig, Store, reply_spec, send};
use serde_json::json;
use std::{fs, path::PathBuf};

struct Env {
    _tmp: tempfile::TempDir,
    cfg: CapsuleConfig,
    root: PathBuf,
}

fn env() -> Env {
    let scratch = env!("CARGO_TARGET_TMPDIR");
    fs::create_dir_all(scratch).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix("batch-test-")
        .tempdir_in(scratch)
        .unwrap();
    let root = tmp.path().to_path_buf();
    fs::create_dir_all(root.join("work")).unwrap();
    fs::create_dir_all(root.join("code/src")).unwrap();
    fs::write(
        root.join("code/src/a.rs"),
        "fn one() {}\nfn quoted_line_here() {}\n",
    )
    .unwrap();
    let cfg = CapsuleConfig {
        home: root.join("mailbox"),
        work: root.join("work"),
        queue_db: root.join("queue.db"),
        herdr: None,
        workspace: None,
        pane: None,
        from: Some("herdr-mcp".into()),
        now: None,
        ..CapsuleConfig::default()
    };
    Env {
        _tmp: tmp,
        cfg,
        root,
    }
}

/// The postman's part: claim `to`'s next task and record its delivery.
fn deliver(e: &Env, to: &str, delivery: &str) -> String {
    let mut q = herdr_queue::Queue::open(&e.cfg.queue_db).unwrap();
    let (item, lease) = q
        .claim(&format!("mail-{to}"), 600_000, 1)
        .unwrap()
        .expect("a queued task");
    q.set_delivery(
        &lease,
        delivery,
        json!({"pane": "w1:p1", "submitted": true}),
        2,
    )
    .unwrap();
    item.payload["id"].as_str().unwrap().to_string()
}

/// The worker's part: write a report and reply done (its own check runs
/// here, worker-side, as `capsule reply` would).
fn reply(e: &Env, task: &str, delivery: &str, body: &str) {
    let report = e.cfg.work.join(format!("{task}-report.md"));
    fs::write(&report, body).unwrap();
    let spec = reply_spec(
        &format!("{task}@{delivery}"),
        "done".into(),
        "finished".into(),
        vec![format!("file={}::report", report.display())],
        &e.cfg,
    )
    .unwrap();
    send(spec, &e.cfg).unwrap();
}

fn brief(e: &Env, name: &str) -> String {
    let p = e.cfg.work.join(format!("{name}.md"));
    fs::write(&p, "brief").unwrap();
    format!("file={}::brief", p.display())
}

#[test]
fn a_batch_is_verified_on_the_operators_side_and_redone() {
    let e = env();
    let check = format!(
        "capsule:check evidence --root {} --min-evidence 1 --min-ideas 1",
        e.root.join("code").display()
    );
    let spec = |to: &str, task: &str| TaskSpec {
        to: to.into(),
        task: task.into(),
        summary: format!("research {task}"),
        artifacts: vec![brief(&e, task)],
        check: Some(check.clone()),
        redo_of: None,
    };
    let b = batch::mint_batch().unwrap();
    let sent = batch::send_batch(
        &e.cfg,
        &b,
        vec![spec("good", "alpha"), spec("liar", "beta")],
    )
    .unwrap();
    assert_eq!(sent.sent.len(), 2);
    // Sending the same tasks again (a resumed run) sends nothing.
    let again = batch::send_batch(&e.cfg, &b, vec![spec("good", "alpha")]).unwrap();
    assert_eq!((again.sent.len(), again.skipped.len()), (0, 1));

    let mut store = Store::open(&e.cfg.queue_db).unwrap();
    let s = batch::status(&mut store, &b).unwrap();
    assert_eq!((s.total, s.waiting, s.settled), (2, 2, false));

    let alpha = deliver(&e, "good", "d-a");
    let beta = deliver(&e, "liar", "d-b");
    let honest = "IDEA x\nEVIDENCE src/a.rs:2 \"fn quoted_line_here\"\n";
    reply(&e, &alpha, "d-a", honest);
    reply(&e, &beta, "d-b", honest);
    // The liar's report changes after its own (worker-side) check passed.
    fs::write(
        e.cfg.work.join(format!("{beta}-report.md")),
        "IDEA x\nEVIDENCE src/a.rs:1 \"fn invented_function\"\n",
    )
    .unwrap();

    let s = batch::status(&mut store, &b).unwrap();
    assert_eq!((s.replied, s.waiting, s.settled), (2, 0, true));

    let v = batch::verify(&e.cfg, &b).unwrap();
    let verdicts: Vec<_> = v
        .checked
        .iter()
        .map(|c| (c.task.as_str(), c.verdict.as_str()))
        .collect();
    assert_eq!(verdicts, [("alpha", "verified"), ("beta", "refuted")]);
    assert_eq!((v.status.verified, v.status.rejected), (1, 1));
    // Verdicts are kept: verifying again checks nothing new.
    assert!(batch::verify(&e.cfg, &b).unwrap().checked.is_empty());

    let redo = batch::redo(&e.cfg, &b, "good").unwrap();
    assert_eq!(redo.sent.len(), 1);
    assert_eq!(redo.sent[0].task, "beta-r1");
    let s = batch::status(&mut store, &b).unwrap();
    assert_eq!((s.total, s.verified, s.rejected, s.waiting), (2, 1, 0, 1));

    let gamma = deliver(&e, "good", "d-c");
    reply(&e, &gamma, "d-c", honest);
    let v = batch::verify(&e.cfg, &b).unwrap();
    assert_eq!(v.status.verified, 2);

    let (artifacts, list) =
        batch::accepted_reports(&mut store, std::slice::from_ref(&b), &e.cfg.work.join(&b))
            .unwrap();
    assert_eq!(artifacts.len(), 2);
    let listed = fs::read_to_string(list).unwrap();
    assert!(listed.contains(&format!("{alpha}-report.md")), "{listed}");
    assert!(!listed.contains(&format!("{beta}-report.md")), "{listed}");
}

#[test]
fn a_verified_plan_lays_out_tasks_for_allowed_members_only() {
    let e = env();
    let b = batch::mint_batch().unwrap();
    let plan_check = "capsule:check plan --allow good,other --min 1 --max 4";
    batch::send_batch(
        &e.cfg,
        &b,
        vec![TaskSpec {
            to: "planner".into(),
            task: "plan".into(),
            summary: "plan the research".into(),
            artifacts: vec![brief(&e, "instruction")],
            check: Some(plan_check.into()),
            redo_of: None,
        }],
    )
    .unwrap();
    fs::write(e.cfg.work.join("t1.md"), "brief one").unwrap();
    fs::write(e.cfg.work.join("t2.md"), "brief two").unwrap();
    let id = deliver(&e, "planner", "d-p");
    reply(
        &e,
        &id,
        "d-p",
        "TASK topic-one good t1.md\nTASK topic-two other t2.md\n",
    );
    assert_eq!(batch::verify(&e.cfg, &b).unwrap().status.verified, 1);

    let mut store = Store::open(&e.cfg.queue_db).unwrap();
    let allow = vec!["good".to_string(), "other".to_string()];
    let tasks = batch::plan_tasks(&mut store, &b, &allow, Some("true"), &[]).unwrap();
    let rows: Vec<_> = tasks
        .iter()
        .map(|t| (t.task.as_str(), t.to.as_str()))
        .collect();
    assert_eq!(rows, [("topic-one", "good"), ("topic-two", "other")]);
    assert!(
        tasks[0].artifacts[0].ends_with("t1.md::brief"),
        "{:?}",
        tasks[0].artifacts
    );

    // The operator narrows who may work after the plan was checked: refused.
    let narrow = vec!["good".to_string()];
    let err = batch::plan_tasks(&mut store, &b, &narrow, None, &[]).unwrap_err();
    assert!(err.to_string().contains("not allowed"), "{err}");
}
