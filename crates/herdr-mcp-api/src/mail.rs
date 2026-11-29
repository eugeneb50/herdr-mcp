//! Queries and statistics for mailboxes, stored as `mail-<label>` queues.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use crate::recipe::QueueItemResponse as MailItemResponse;

/// Query for a page of mailbox items with their event histories.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailListQuery {
    /// Exact recipient label.
    pub to: Option<String>,
    /// Queue status (queued, running, done, dead, or cancelled).
    pub status: Option<String>,
    /// Maximum number of results. Defaults to 100 and is capped at 1000.
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailItemQuery {
    /// Exact queue item ID, as returned in the list's item object.
    pub id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailStatsQuery {
    /// Count events at or after this Unix epoch millisecond.
    #[schemars(range(min = 0))]
    pub since: Option<i64>,
}

/// Gauges and last activity describe the retained mailbox. Counters and
/// latency samples honor the requested window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailLabelStats {
    pub to: String,
    pub depth: u64,
    pub in_flight: u64,
    pub delivered: u64,
    pub replied: u64,
    pub failed: u64,
    pub dead: u64,
    pub median_reply_ms: Option<f64>,
    pub p90_reply_ms: Option<i64>,
    pub last_activity_at: Option<i64>,
}

/// One task of a [`MailSendRequest`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailTask {
    /// Recipient pane label (its mailbox must be listed in `mail.labels` to be delivered).
    pub to: String,
    /// Task name: also names its report file. Unique in the batch.
    pub task: String,
    /// One line, at most 120 chars, typed into the agent's pane.
    pub summary: String,
    /// Brief text, written to a file in the batch's work dir and attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    /// More artifacts, as `capsule send --artifact` (`KIND=REF[::note]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Reply check for this task; defaults to the request's `check`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

/// Send tasks as one batch. Replies go to the batch's pull-only inbox.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailSendRequest {
    /// The batch to join (a mailbox-label-like name); a new one when absent.
    /// A task name the batch already has is skipped, so sending again never
    /// sends twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<MailTask>,
    /// A batch whose verified plan report (`TASK <id> <label> <brief>` rows)
    /// adds one task per row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_from: Option<String>,
    /// With `plan_from`: comma-separated labels a plan row may name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<String>,
    /// Reply check for tasks without their own. `@reports` is replaced by
    /// the list file of `artifacts_from`'s accepted reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Artifacts added to every task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Comma-separated batches whose verified reports are attached to every task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_from: Option<String>,
}

/// A batch to wait on, verify or redo.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailBatchQuery {
    pub batch: String,
    /// `mail_wait`: give up after this long and return the counts so far
    /// (`settled: false`). Defaults to `mail.reply-wait-ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Re-send a batch's rejected tasks to another member.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailRedoRequest {
    pub batch: String,
    pub to: String,
}
