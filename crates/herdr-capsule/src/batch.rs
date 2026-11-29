//! Batches: tasks sent together, waited on together and verified together.
//!
//! A batch is the `batch` field of its task capsules; everything else is
//! read back from the queue: a task's state from its item status, its reply
//! from the id the queue recorded when the reply settled it, and its verdict
//! from the last `verified` / `refuted` / `invalid` event on its item. So a
//! batch survives a restart and a resumed run sees where it got to.
//!
//! [`verify`] re-runs each reply's pinned check on the caller's side: the
//! worker's own pass is a claim until the operator's run of the same check
//! agrees.

use crate::builtin::{brief_path, plan_rows};
use crate::capsule::Artifact;
use crate::{
    Capsule, CapsuleConfig, Outcome, Result, SendSpec, Store, check_files, decisive, fail, run_any,
    send,
};
use herdr_queue::{Item, ItemStatus, QueueEvent};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::HashSet, fs, path::PathBuf};

/// The event kinds a verdict is recorded under.
pub const VERDICTS: [&str; 3] = ["verified", "refuted", "invalid"];

/// One task to send.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskSpec {
    pub to: String,
    pub task: String,
    pub summary: String,
    /// `KIND=REF[::note]`, as `capsule send --artifact`.
    pub artifacts: Vec<String>,
    pub check: Option<String>,
    pub redo_of: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SentTask {
    pub task: String,
    pub to: String,
    pub capsule: String,
}

/// What [`send_batch`] did. A task whose name the batch already has is
/// skipped, so sending again (a resumed run) does not send twice.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BatchSent {
    pub batch: String,
    pub sent: Vec<SentTask>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Queued or delivered, no reply yet.
    Waiting,
    Replied,
    /// Dead or cancelled without a reply.
    Expired,
}

/// A live task of a batch (one no redo replaced).
#[derive(Debug, Clone, Serialize)]
pub struct BatchTask {
    pub task: String,
    pub to: String,
    pub capsule: String,
    pub state: TaskState,
    /// The reply capsule id.
    pub reply: Option<String>,
    /// The last verdict recorded: `verified`, `refuted` or `invalid`.
    pub verdict: Option<String>,
    #[serde(skip)]
    item_id: String,
    #[serde(skip)]
    cap: Capsule,
}

/// Counts only: a flow branches on these, an operator reads them.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BatchStatus {
    pub batch: String,
    pub total: usize,
    pub waiting: usize,
    pub replied: usize,
    pub expired: usize,
    pub verified: usize,
    pub rejected: usize,
    /// Nothing is still waiting.
    pub settled: bool,
}

/// Reply ids and verdict reasons, never report text.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Verdict {
    pub task: String,
    pub to: String,
    pub capsule: String,
    pub verdict: String,
    pub exit: Option<i32>,
    pub why: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BatchVerified {
    pub batch: String,
    /// Verdicts reached by this call (earlier ones are kept, not redone).
    pub checked: Vec<Verdict>,
    pub status: BatchStatus,
}

/// A new batch name: a valid mailbox label (`b-<word>`), so it doubles as
/// the pull-only inbox its replies go to.
pub fn mint_batch() -> Result<String> {
    Ok(format!("b-{}", crate::capsule_id()?))
}

fn valid_batch(batch: &str) -> Result<()> {
    crate::queue_name(batch).map(|_| ())
}

/// The live tasks of `batch`, in send order.
pub fn tasks(store: &mut Store, batch: &str) -> Result<Vec<BatchTask>> {
    valid_batch(batch)?;
    let mut all = Vec::new();
    for (item, events) in store.batch_items(batch)? {
        let Ok(cap) = Capsule::from_value(&Value::Object(item.payload.clone())) else {
            continue;
        };
        if cap.status != "task" {
            continue;
        }
        let mut t = task_of(item.clone(), &events, cap);
        // A reply settles its task on the postman's next pass; it counts at once.
        if t.state == TaskState::Waiting
            && let Some(delivery) = item.delivery.as_deref()
            && let Some(reply) = store.find_reply(&t.capsule, delivery)?
        {
            t.state = TaskState::Replied;
            t.reply = Some(reply.dedupe_key.unwrap_or(reply.id));
        }
        all.push(t);
    }
    let replaced: HashSet<String> = all.iter().filter_map(|t| t.cap.redo_of.clone()).collect();
    Ok(all
        .into_iter()
        .filter(|t| !replaced.contains(&t.capsule))
        .collect())
}

fn task_of(item: Item, events: &[QueueEvent], cap: Capsule) -> BatchTask {
    let state = match item.status {
        ItemStatus::Queued | ItemStatus::Running => TaskState::Waiting,
        ItemStatus::Done => TaskState::Replied,
        ItemStatus::Dead | ItemStatus::Cancelled => TaskState::Expired,
    };
    let reply = item
        .result
        .as_ref()
        .and_then(|r| r["reply"].as_str())
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    let verdict = events
        .iter()
        .rev()
        .find(|e| VERDICTS.contains(&e.kind.as_str()))
        .map(|e| e.kind.clone());
    BatchTask {
        task: cap.task.clone(),
        to: cap.to.clone(),
        capsule: cap.id.clone(),
        state,
        reply,
        verdict,
        item_id: item.id,
        cap,
    }
}

impl BatchTask {
    fn rejected(&self) -> bool {
        self.state == TaskState::Expired || self.verdict.as_deref().is_some_and(|v| v != "verified")
    }
}

pub fn status(store: &mut Store, batch: &str) -> Result<BatchStatus> {
    let tasks = tasks(store, batch)?;
    let count = |f: &dyn Fn(&BatchTask) -> bool| tasks.iter().filter(|t| f(t)).count();
    let waiting = count(&|t| t.state == TaskState::Waiting);
    Ok(BatchStatus {
        batch: batch.to_string(),
        total: tasks.len(),
        waiting,
        replied: count(&|t| t.state == TaskState::Replied),
        expired: count(&|t| t.state == TaskState::Expired),
        verified: count(&|t| t.verdict.as_deref() == Some("verified")),
        rejected: count(&|t| t.rejected()),
        settled: waiting == 0,
    })
}

/// Send `specs` as tasks of `batch`. Replies go to the batch's own
/// pull-only inbox (`mail-<batch>`), which no pane takes.
pub fn send_batch(cfg: &CapsuleConfig, batch: &str, specs: Vec<TaskSpec>) -> Result<BatchSent> {
    valid_batch(batch)?;
    let mut store = Store::open(&cfg.queue_db)?;
    let mut have: HashSet<String> = store
        .batch_items(batch)?
        .into_iter()
        .filter_map(|(item, _)| {
            item.payload
                .get("task")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    drop(store);
    let mut out = BatchSent {
        batch: batch.to_string(),
        sent: Vec::new(),
        skipped: Vec::new(),
    };
    let mut seen = HashSet::new();
    for spec in &specs {
        if !seen.insert(spec.task.clone()) {
            return Err(fail(format!("task {} is in this send twice", spec.task)));
        }
    }
    for spec in specs {
        if !have.insert(spec.task.clone()) {
            out.skipped.push(spec.task);
            continue;
        }
        let sent = send(
            SendSpec {
                to: spec.to.clone(),
                task: spec.task.clone(),
                status: "task".into(),
                summary: spec.summary,
                artifact: spec.artifacts,
                reply_to: Some(batch.to_string()),
                reply_check: spec.check,
                batch: Some(batch.to_string()),
                redo_of: spec.redo_of,
                ..SendSpec::default()
            },
            cfg,
        )?;
        out.sent.push(SentTask {
            task: spec.task,
            to: spec.to,
            capsule: sent.capsule.id,
        });
    }
    Ok(out)
}

/// Re-run the pinned check of every replied task that has no verdict yet,
/// here, and record the verdict on the task. A reply that is not `done`
/// is refuted without a run; a check whose files changed since the task
/// was sent is invalid.
pub fn verify(cfg: &CapsuleConfig, batch: &str) -> Result<BatchVerified> {
    let mut store = Store::open(&cfg.queue_db)?;
    let mut checked = Vec::new();
    for t in tasks(&mut store, batch)? {
        if t.state != TaskState::Replied || t.verdict.is_some() {
            continue;
        }
        let v = judge(&mut store, cfg, &t)?;
        store.note(
            &t.item_id,
            &v.verdict,
            &json!({ "reply": t.reply, "exit": v.exit, "why": v.why }),
        )?;
        checked.push(v);
    }
    let status = status(&mut store, batch)?;
    Ok(BatchVerified {
        batch: batch.to_string(),
        checked,
        status,
    })
}

fn judge(store: &mut Store, cfg: &CapsuleConfig, t: &BatchTask) -> Result<Verdict> {
    let mut v = Verdict {
        task: t.task.clone(),
        to: t.to.clone(),
        capsule: t.capsule.clone(),
        verdict: "invalid".into(),
        exit: None,
        why: Vec::new(),
    };
    let reply = match &t.reply {
        Some(id) => store.find_capsule(id)?,
        None => None,
    };
    let Some(reply) = reply else {
        v.why
            .push("the task is settled but its reply is not found".into());
        return Ok(v);
    };
    if reply.status != "done" {
        v.verdict = "refuted".into();
        v.why
            .push(format!("the reply is {}, not done", reply.status));
        return Ok(v);
    }
    let Some(check) = t.cap.reply_check.as_deref() else {
        v.verdict = "verified".into();
        v.why.push("no reply check: accepted unchecked".into());
        return Ok(v);
    };
    let now = check_files(check)?;
    for (path, hash) in t.cap.reply_check_files.clone().unwrap_or_default() {
        if now.get(&path) != Some(&hash) {
            v.why.push(format!(
                "check file changed since the task was sent: {path}"
            ));
            return Ok(v);
        }
    }
    let report = report_of(&reply);
    let (exit, output) = run_any(check, report.as_deref(), cfg.check_timeout)?;
    v.exit = Some(exit);
    v.verdict = match Outcome::of_exit(exit) {
        Outcome::Passed => "verified",
        Outcome::Findings => "refuted",
        Outcome::Invalid => "invalid",
    }
    .into();
    v.why = decisive(&output.lines().map(str::to_string).collect::<Vec<_>>());
    Ok(v)
}

/// The report of a reply: its artifact noted `report`.
pub fn report_of(reply: &Capsule) -> Option<PathBuf> {
    reply
        .artifacts
        .iter()
        .find(|a| a.kind == "file" && a.note.as_deref() == Some("report"))
        .map(|a| PathBuf::from(&a.reference))
}

/// The verified tasks of `batch` with their report paths.
pub fn accepted(store: &mut Store, batch: &str) -> Result<Vec<(BatchTask, PathBuf)>> {
    let mut out = Vec::new();
    for t in tasks(store, batch)? {
        if t.verdict.as_deref() != Some("verified") {
            continue;
        }
        let reply = match &t.reply {
            Some(id) => store.find_capsule(id)?,
            None => None,
        };
        if let Some(report) = reply.as_ref().and_then(report_of) {
            out.push((t, report));
        }
    }
    Ok(out)
}

/// Re-send each rejected task of `batch` (expired, refuted or invalid) to
/// `to`, with the same brief and check, as `<task>-r<n>` in the same batch.
pub fn redo(cfg: &CapsuleConfig, batch: &str, to: &str) -> Result<BatchSent> {
    let mut store = Store::open(&cfg.queue_db)?;
    let specs = tasks(&mut store, batch)?
        .into_iter()
        .filter(BatchTask::rejected)
        .map(|t| TaskSpec {
            to: to.to_string(),
            task: redo_name(&t.task),
            summary: t.cap.summary.clone(),
            artifacts: t
                .cap
                .artifacts
                .iter()
                .filter(|a| a.kind != "log")
                .map(artifact_arg)
                .collect(),
            check: t.cap.reply_check.clone(),
            redo_of: Some(t.capsule.clone()),
        })
        .collect();
    drop(store);
    send_batch(cfg, batch, specs)
}

/// `t` → `t-r1`, `t-r1` → `t-r2`.
fn redo_name(task: &str) -> String {
    if let Some((base, n)) = task.rsplit_once("-r")
        && let Ok(n) = n.parse::<u32>()
    {
        return format!("{base}-r{}", n + 1);
    }
    format!("{task}-r1")
}

fn artifact_arg(a: &Artifact) -> String {
    match &a.note {
        Some(note) => format!("{}={}::{note}", a.kind, a.reference),
        None => format!("{}={}", a.kind, a.reference),
    }
}

/// The tasks a verified plan in `plan_batch` lays out: one per `TASK <id>
/// <label> <brief>` row of each accepted plan report. Every label must be
/// in `allow`: the plan names topics, the operator names who may work.
pub fn plan_tasks(
    store: &mut Store,
    plan_batch: &str,
    allow: &[String],
    check: Option<&str>,
    extra: &[String],
) -> Result<Vec<TaskSpec>> {
    let accepted = accepted(store, plan_batch)?;
    if accepted.is_empty() {
        return Err(fail(format!("batch {plan_batch} has no verified plan")));
    }
    let mut out = Vec::new();
    for (_, report) in accepted {
        let text = fs::read_to_string(&report)?;
        let base = report.parent().map(PathBuf::from).unwrap_or_default();
        for row in plan_rows(&text) {
            if !allow.iter().any(|a| a == row.label) {
                return Err(fail(format!(
                    "plan row {} names {}, which is not allowed",
                    row.id, row.label
                )));
            }
            let mut artifacts = vec![format!(
                "file={}::brief",
                brief_path(&base, row.brief).display()
            )];
            artifacts.extend(extra.iter().cloned());
            out.push(TaskSpec {
                to: row.label.to_string(),
                task: row.id.to_string(),
                summary: format!("research {}: brief attached", row.id),
                artifacts,
                check: check.map(str::to_string),
                redo_of: None,
            });
        }
    }
    Ok(out)
}

/// Artifacts for every accepted report of `batches`, and the path of a
/// list file naming them (for `capsule:check cites --reports <list>`),
/// written under `dir`.
pub fn accepted_reports(
    store: &mut Store,
    batches: &[String],
    dir: &std::path::Path,
) -> Result<(Vec<String>, PathBuf)> {
    let mut artifacts = Vec::new();
    let mut list = String::new();
    for batch in batches {
        for (t, report) in accepted(store, batch)? {
            artifacts.push(format!("file={}::report-{}", report.display(), t.task));
            list.push_str(&format!("{}\n", report.display()));
        }
    }
    if artifacts.is_empty() {
        return Err(fail("no verified reports to hand on"));
    }
    fs::create_dir_all(dir)?;
    let path = dir.join("accepted-reports.txt");
    fs::write(&path, list)?;
    Ok((artifacts, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redo_names_count_up() {
        assert_eq!(redo_name("durable"), "durable-r1");
        assert_eq!(redo_name("durable-r1"), "durable-r2");
        assert_eq!(redo_name("ui-rework"), "ui-rework-r1");
    }
}
