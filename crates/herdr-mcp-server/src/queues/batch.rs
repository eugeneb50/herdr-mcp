//! `mail_send` / `mail_wait` / `mail_verify` / `mail_redo`: batches of
//! capsule tasks, driven from herdr-mcp (a collection, the playground, an
//! MCP client) through the same herdr-capsule code the `capsule` CLI runs.
//!
//! Results are counts, ids and verdicts, never report text: a caller learns
//! what passed, and reads a report only by asking for it.

use super::*;
use herdr_capsule::CapsuleConfig;
use herdr_capsule::batch::{self, BatchSent, BatchStatus, BatchVerified, TaskSpec};
use herdr_mcp_api::mail::{MailBatchQuery, MailRedoRequest, MailSendRequest};
use serde::Serialize;

/// The name a batch's sends go out under.
const SENDER: &str = "herdr-mcp";

/// What `mail_send` did, and which recipients the postman will not deliver
/// to until they are listed in `mail.labels`.
#[derive(Debug, Serialize)]
pub(crate) struct MailSent {
    #[serde(flatten)]
    pub sent: BatchSent,
    pub not_listed: Vec<String>,
}

/// `mail_verify`'s answer: each new verdict without the check's output
/// (that stays on the task's history), and the batch's counts.
#[derive(Debug, Serialize)]
pub(crate) struct MailVerified {
    pub batch: String,
    pub checked: Vec<CheckedTask>,
    #[serde(flatten)]
    pub status: BatchStatus,
}

#[derive(Debug, Serialize)]
pub(crate) struct CheckedTask {
    pub task: String,
    pub to: String,
    pub capsule: String,
    pub verdict: String,
}

impl From<BatchVerified> for MailVerified {
    fn from(v: BatchVerified) -> Self {
        Self {
            batch: v.batch,
            checked: v
                .checked
                .into_iter()
                .map(|c| CheckedTask {
                    task: c.task,
                    to: c.to,
                    capsule: c.capsule,
                    verdict: c.verdict,
                })
                .collect(),
            status: v.status,
        }
    }
}

fn config(server: &HerdrMcpServer) -> CapsuleConfig {
    let settings = crate::read(&server.settings);
    CapsuleConfig {
        work: settings.path(MAIL_WORK_DIR),
        queue_db: server.persistence.data_dir().join("queue.db"),
        check_timeout: Duration::from_millis(settings.number(MAIL_CHECK_TIMEOUT_MS)),
        herdr: None,
        workspace: None,
        pane: None,
        from: Some(SENDER.into()),
        now: None,
        ..CapsuleConfig::default()
    }
}

fn list(csv: Option<&str>) -> Vec<String> {
    csv.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Run blocking capsule work off the runtime; its errors are the caller's.
async fn blocking<T: Send + 'static>(
    service: &QueueService,
    f: impl FnOnce() -> herdr_capsule::Result<T> + Send + 'static,
) -> Result<T> {
    service
        .0
        .tracker
        .spawn_blocking(f)
        .await
        .context("mail batch task")?
        .map_err(|e| invalid(e.to_string()))
}

impl QueueService {
    pub(crate) async fn mail_send(
        &self,
        server: &HerdrMcpServer,
        req: MailSendRequest,
    ) -> Result<MailSent> {
        let cfg = config(server);
        let listed = crate::read(&server.settings).labels(MAIL_LABELS);
        let sent = blocking(self, move || {
            let batch = match req.batch {
                Some(b) => b,
                None => batch::mint_batch()?,
            };
            let mut store = herdr_capsule::Store::open(&cfg.queue_db)?;
            let mut shared = req.artifacts.clone();
            let mut check = req.check.clone();
            let from = list(req.artifacts_from.as_deref());
            if !from.is_empty() {
                let (reports, list_file) =
                    batch::accepted_reports(&mut store, &from, &cfg.work.join(&batch))?;
                shared.extend(reports);
                check = check.map(|c| c.replace("@reports", &list_file.display().to_string()));
            }
            let mut specs = Vec::new();
            for t in req.tasks {
                let mut artifacts = Vec::new();
                if let Some(text) = &t.brief {
                    herdr_capsule::report_path_parts(&[("task", t.task.as_str())])?;
                    let dir = cfg.work.join(&batch);
                    std::fs::create_dir_all(&dir)?;
                    let path = dir.join(format!("{}-brief.md", t.task));
                    std::fs::write(&path, text)?;
                    artifacts.push(format!("file={}::brief", path.display()));
                }
                artifacts.extend(t.artifacts);
                artifacts.extend(shared.iter().cloned());
                specs.push(TaskSpec {
                    to: t.to,
                    task: t.task,
                    summary: t.summary,
                    artifacts,
                    check: t.check.or_else(|| check.clone()),
                    redo_of: None,
                });
            }
            if let Some(plan) = &req.plan_from {
                let allow = list(req.allow.as_deref());
                if allow.is_empty() {
                    return Err(herdr_capsule::fail("plan_from needs allow: who may work"));
                }
                specs.extend(batch::plan_tasks(
                    &mut store,
                    plan,
                    &allow,
                    check.as_deref(),
                    &shared,
                )?);
            }
            drop(store);
            if specs.is_empty() {
                return Err(herdr_capsule::fail(
                    "nothing to send: give tasks or plan_from",
                ));
            }
            batch::send_batch(&cfg, &batch, specs)
        })
        .await?;
        let mut not_listed: Vec<String> = sent
            .sent
            .iter()
            .map(|t| t.to.clone())
            .filter(|to| !listed.contains(to))
            .collect();
        not_listed.sort();
        not_listed.dedup();
        self.0.mail_wake.notify_one();
        Ok(MailSent { sent, not_listed })
    }

    /// The batch's counts once nothing in it is waiting, or at the timeout.
    pub(crate) async fn mail_wait(
        &self,
        server: &HerdrMcpServer,
        query: MailBatchQuery,
    ) -> Result<BatchStatus> {
        let timeout = query
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| duration(server, MAIL_REPLY_WAIT_MS));
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let cfg = config(server);
            let batch = query.batch.clone();
            let status = blocking(self, move || {
                let mut store = herdr_capsule::Store::open(&cfg.queue_db)?;
                batch::status(&mut store, &batch)
            })
            .await?;
            if status.total == 0 {
                return Err(invalid(format!("batch {} has no tasks", query.batch)));
            }
            let now = tokio::time::Instant::now();
            if status.settled || now >= deadline {
                return Ok(status);
            }
            let tick = duration(server, QUEUE_TICK_MS).max(Duration::from_millis(200));
            tokio::select! {
                () = self.0.root.cancelled() => return Ok(status),
                () = tokio::time::sleep(tick.min(deadline - now)) => {}
            }
        }
    }

    pub(crate) async fn mail_verify(
        &self,
        server: &HerdrMcpServer,
        query: MailBatchQuery,
    ) -> Result<MailVerified> {
        let cfg = config(server);
        let verified = blocking(self, move || batch::verify(&cfg, &query.batch)).await?;
        Ok(verified.into())
    }

    pub(crate) async fn mail_redo(
        &self,
        server: &HerdrMcpServer,
        req: MailRedoRequest,
    ) -> Result<MailSent> {
        let cfg = config(server);
        let listed = crate::read(&server.settings).labels(MAIL_LABELS);
        let to = req.to.clone();
        let sent = blocking(self, move || batch::redo(&cfg, &req.batch, &req.to)).await?;
        self.0.mail_wake.notify_one();
        let not_listed = if sent.sent.is_empty() || listed.contains(&to) {
            Vec::new()
        } else {
            vec![to]
        };
        Ok(MailSent { sent, not_listed })
    }
}
