//! Sending a capsule: the one path the `capsule` CLI and the herdr-mcp server
//! share. Validates the spec, runs its check, and pushes it to its mailbox.

use crate::capsule::{
    Artifact, Capsule, Check, Rollup, artifact, no_control_chars, normalize_summary,
    report_path_parts,
};
use crate::check::{check_files, decisive, reply_check_of, run_any};
use crate::{CapsuleConfig, Error, Result, Store, fail, py_repr};
use serde_json::Value;
use std::{collections::HashSet, fs, io::Write, path::Path};

/// What to send. A reply is built from its task by [`reply_spec`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SendSpec {
    pub to: String,
    pub task: String,
    pub status: String,
    pub summary: String,
    pub artifact: Vec<String>,
    pub check: Option<String>,
    pub re: Option<String>,
    /// The delivery this reply answers.
    pub delivery: Option<String>,
    pub rollup: Option<String>,
    pub reply_to: Option<String>,
    pub reply_check: Option<String>,
    /// For a task: the batch it joins.
    pub batch: Option<String>,
    /// For a task: the task capsule it redoes.
    pub redo_of: Option<String>,
}

/// A sent capsule and what could not be done on the side (no trigger event).
#[derive(Debug, Clone)]
pub struct Sent {
    pub capsule: Capsule,
    pub warnings: Vec<String>,
}

/// `mail-<to>`, refusing a name that is not a mailbox label.
pub fn queue_name(to: &str) -> Result<String> {
    let valid = to
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && to
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !valid {
        return Err(fail(format!(
            "bad mailbox name {}: want [a-z0-9][a-z0-9_-]*",
            py_repr(to)
        )));
    }
    Ok(format!("mail-{to}"))
}

/// The sender's name: `CAPSULE_FROM`, else one minted per pane and kept.
pub fn callsign(cfg: &CapsuleConfig) -> Result<String> {
    if let Some(from) = &cfg.from {
        return Ok(from.clone());
    }
    let pane = cfg.pane.as_deref().unwrap_or("shell");
    let path = cfg.home.join(".callsigns.json");
    let mut known: serde_json::Map<String, Value> = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path)?)?
    } else {
        serde_json::Map::new()
    };
    if let Some(name) = known.get(pane).and_then(Value::as_str) {
        return Ok(name.to_string());
    }
    let taken: HashSet<String> = known
        .values()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let name = crate::mint(&taken, &taken)?;
    fs::create_dir_all(&cfg.home)?;
    known.insert(pane.to_string(), Value::String(name.clone()));
    fs::write(&path, serde_json::to_string_pretty(&known)?)?;
    Ok(name)
}

/// The herdr CLI used for send's optional metadata announcement.
struct CliHerdr(String);
impl CliHerdr {
    fn report_metadata(&self, workspace: &str, tokens: &[(&str, &str)]) -> Result<()> {
        let mut args = vec![
            "workspace",
            "report-metadata",
            workspace,
            "--source",
            "capsule",
            "--ttl-ms",
            "5000",
        ];
        let pairs: Vec<String> = tokens.iter().map(|(k, v)| format!("{k}={v}")).collect();
        for pair in &pairs {
            args.push("--token");
            args.push(pair);
        }
        let out = std::process::Command::new(&self.0).args(&args).output()?;
        if out.status.success() {
            Ok(())
        } else {
            let bytes = if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            };
            let msg = String::from_utf8_lossy(bytes).trim().to_string();
            Err(fail(format!("herdr workspace report-metadata: {msg}")))
        }
    }
}

/// The warning when the trigger event could not be announced.
fn announce(cfg: &CapsuleConfig, cap: &Capsule) -> Option<String> {
    let Some(bin) = &cfg.herdr else {
        return Some("not in a herdr pane: no trigger event".to_string());
    };
    let Some(workspace) = cfg.workspace.as_deref() else {
        return Some("not in a herdr pane: no trigger event".to_string());
    };
    let tokens = [
        ("capsule", cap.id.as_str()),
        ("task", cap.task.as_str()),
        ("status", cap.status.as_str()),
        ("from", cap.from.as_str()),
        ("to", cap.to.as_str()),
        ("path", ""),
    ];
    match CliHerdr(bin.display().to_string()).report_metadata(workspace, &tokens) {
        Ok(()) => None,
        Err(e) => Some(format!("trigger event failed: {e}")),
    }
}

/// The send a `reply` stands for: the task names recipient, task and report.
pub fn reply_spec(
    token: &str,
    status: String,
    summary: String,
    mut artifact: Vec<String>,
    cfg: &CapsuleConfig,
) -> Result<SendSpec> {
    let (id, delivery) = match token.split_once('@') {
        Some((id, d)) if !d.is_empty() => (id, d.to_string()),
        _ => {
            return Err(fail(format!(
                "reply needs <id>@<delivery>: copy it from the delivery text (got {})",
                py_repr(token)
            )));
        }
    };
    let mut store = Store::open(&cfg.queue_db)?;
    let task = store.find_capsule(id)?.ok_or_else(|| {
        fail(format!(
            "no capsule {}: copy <id>@<delivery> from the delivery text",
            py_repr(id)
        ))
    })?;
    if task.status != "task" {
        return Err(fail(format!(
            "{id} is a {} capsule, not a task",
            task.status
        )));
    }
    let Some(recorded) = store.delivery_record(&task.id, &delivery)? else {
        return Err(fail(format!(
            "task {id} has no delivered event for delivery {delivery}; copy <id>@<delivery> from the delivery text"
        )));
    };
    // Refuse before the reply check runs; `push_unique` enforces it again in
    // the queue transaction for a reply racing this one.
    if let Some(reply) = store.find_reply(&task.id, &delivery)? {
        return Err(fail(format!(
            "task {id} delivery {delivery} already has its reply {}; nothing sent",
            reply.dedupe_key.unwrap_or(reply.id)
        )));
    }
    // The path the postman told the agent wins over this CLI's own work dir.
    let report = recorded.unwrap_or_else(|| crate::report_path(cfg, &task.task, &task.id));
    if report.is_file() {
        artifact.insert(0, format!("file={}::report", report.display()));
    } else if status == "done" && artifact.is_empty() {
        return Err(fail(format!(
            "write your report first: {} (then run this reply again)",
            report.display()
        )));
    }
    Ok(SendSpec {
        to: task.reply_to.clone().unwrap_or_else(|| task.from.clone()),
        task: task.task.clone(),
        status,
        summary,
        artifact,
        re: Some(task.id.clone()),
        delivery: Some(delivery),
        ..SendSpec::default()
    })
}

/// Validate `spec`, run its check, and push it to `mail-<to>`.
pub fn send(spec: SendSpec, cfg: &CapsuleConfig) -> Result<Sent> {
    let re = spec.re.as_deref().unwrap_or("");
    let reply_to = spec.reply_to.as_deref().unwrap_or("");
    let reply_check = spec.reply_check.as_deref().unwrap_or("");
    let check_arg = spec.check.as_deref().unwrap_or("");
    let delivery = spec.delivery.as_deref().unwrap_or("");
    no_control_chars(
        &[
            ("summary", spec.summary.as_str()),
            ("task", spec.task.as_str()),
            ("to", spec.to.as_str()),
            ("re", re),
            ("reply_to", reply_to),
            ("reply_check", reply_check),
            ("check", check_arg),
            ("delivery", delivery),
        ],
        &spec.artifact,
    )?;
    report_path_parts(&[("task", spec.task.as_str())])?;
    if !reply_to.is_empty() && !herdr_queue::valid_queue_name(&format!("mail-{reply_to}")) {
        return Err(fail(format!(
            "--reply-to {reply_to:?}: use a mailbox label (lowercase letters, digits, - and _)"
        )));
    }
    let summary = normalize_summary(&spec.summary);
    if summary.is_empty() {
        return Err(fail("--summary is empty"));
    }
    if summary.chars().count() > cfg.summary_max {
        return Err(fail(format!(
            "--summary is {} chars, max {}. Terse: drop articles and filler; detail goes in an --artifact file",
            summary.chars().count(),
            cfg.summary_max
        )));
    }
    let mut arts = Vec::new();
    for a in &spec.artifact {
        arts.push(artifact(a, cfg)?);
    }
    if (spec.status == "done" || spec.status == "task") && arts.is_empty() {
        let what = if spec.status == "done" {
            "its work"
        } else {
            "its brief"
        };
        return Err(fail(format!(
            "`{}` must point at {what}: add --artifact KIND=REF",
            spec.status
        )));
    }
    if spec.status != "task"
        && (spec.reply_check.is_some()
            || spec.reply_to.is_some()
            || spec.batch.is_some()
            || spec.redo_of.is_some())
    {
        return Err(fail("--reply-to/--reply-check are for --status task"));
    }
    let mut roll = None;
    if let Some(index) = &spec.rollup {
        let idx = Path::new(index).canonicalize()?;
        if !idx.is_file() {
            return Err(fail(format!("--rollup {index}: no such index")));
        }
        let n = fs::read_to_string(&idx)?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
        if n == 0 {
            return Err(fail(format!("--rollup {index}: empty index")));
        }
        if arts
            .first()
            .is_none_or(|a| a.kind != "capsules" || a.reference != idx.display().to_string())
        {
            return Err(fail(
                "--rollup INDEX must be this send's FIRST artifact, kind capsules",
            ));
        }
        roll = Some(Rollup { count: n });
    }
    let mut store = Store::open(&cfg.queue_db)?;
    // An agent answering its delivered task without --re would leave the task
    // open until its deadline: point it at the one reply that closes it.
    if spec.re.is_none()
        && matches!(spec.status.as_str(), "done" | "fail" | "block")
        && let Some(pane) = cfg.pane.as_deref()
        && let Some((task, delivery)) = store.open_delivery(pane)?
        && task.task == spec.task
    {
        return Err(fail(format!(
            "task {} was delivered to you and is waiting for its reply; send it with: {} reply {}@{} {} \"<=120 chars>\"",
            task.task,
            crate::shlex_quote(&cfg.exe),
            task.id,
            delivery,
            spec.status
        )));
    }
    let cid = crate::capsule_id()?;
    let check_cmd = if spec.re.is_some() && spec.status != "task" {
        reply_check_of(&mut store, re, spec.check.as_deref())?
    } else {
        spec.check.clone()
    };
    let mut check_record = None;
    if let Some(cmd) = check_cmd {
        let report = report_of(&arts);
        let (exit, output) = run_any(&cmd, report.as_deref(), cfg.check_timeout)?;
        let why = decisive(&output.lines().map(str::to_string).collect::<Vec<_>>());
        if spec.status == "done" {
            match crate::Outcome::of_exit(exit) {
                crate::Outcome::Passed => {}
                crate::Outcome::Findings => return Err(Error::CheckFailed { exit, why }),
                crate::Outcome::Invalid => return Err(Error::CheckInvalid { exit, why }),
            }
        }
        check_record = Some(Check {
            cmd: cmd.clone(),
            exit,
            why: (exit != 0).then_some(why),
        });
        if exit != 0 {
            let logs = cfg.home.join("logs");
            fs::create_dir_all(&logs)?;
            let log = logs.join(format!("{cid}.log"));
            // create_new: a later send whose id collides must never overwrite this log.
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&log)?
                .write_all(output.as_bytes())?;
            arts.push(Artifact {
                kind: "log".to_string(),
                reference: log.display().to_string(),
                size: Some(crate::capsule::size(&log)?),
                note: Some("full check output".to_string()),
                ..Artifact::default()
            });
        }
    }
    let mut cap = Capsule {
        v: 2,
        id: cid,
        task: spec.task.clone(),
        from: callsign(cfg)?,
        to: spec.to.clone(),
        status: spec.status.clone(),
        summary,
        artifacts: arts,
        re: spec.re.clone(),
        delivery: spec.delivery.clone(),
        pane: cfg.pane.clone(),
        at: send_time(cfg)?,
        ..Capsule::default()
    };
    if spec.status == "task" {
        cap.reply_to = Some(spec.reply_to.clone().unwrap_or_else(|| "lead".to_string()));
        if let Some(rc) = &spec.reply_check {
            cap.reply_check = Some(rc.clone());
            cap.reply_check_files = Some(check_files(rc)?);
        }
        cap.batch = spec.batch.clone();
        cap.redo_of = spec.redo_of.clone();
    }
    cap.rollup = roll;
    cap.check = check_record;
    let queue = queue_name(&spec.to)?;
    crate::store::push_unique(
        &mut store,
        &queue,
        &mut cap,
        cfg.max_attempts,
        crate::capsule_id,
    )?;
    let warnings = announce(cfg, &cap).into_iter().collect();
    Ok(Sent {
        capsule: cap,
        warnings,
    })
}

/// The report a check reads: the artifact noted `report`, else the first file.
fn report_of(arts: &[Artifact]) -> Option<std::path::PathBuf> {
    arts.iter()
        .find(|a| a.kind == "file" && a.note.as_deref() == Some("report"))
        .or_else(|| arts.iter().find(|a| a.kind == "file"))
        .map(|a| std::path::PathBuf::from(&a.reference))
}

fn send_time(cfg: &CapsuleConfig) -> Result<String> {
    if let Some(now) = &cfg.now {
        if cfg.home.to_string_lossy()
            == crate::home_dir()
                .join("code/herdr-mcp-refs/mailbox")
                .to_string_lossy()
        {
            return Err(fail("CAPSULE_NOW requires a non-default CAPSULE_HOME"));
        }
        return Ok(now.clone());
    }
    Ok(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}
