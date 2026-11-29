//! One execution of a job. The daemon keeps the recent runs in `runs.json`
//! and the output of each in its own log file.

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::metrics::Resources;
use crate::usage::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// The schedule's time came.
    Schedule,
    /// The time passed while the Mac slept or LocalCron was not running.
    CatchUp,
    /// Someone asked: the app, the CLI or an agent.
    Manual,
    /// Someone asked to run the next scheduled time now (`run_job` with
    /// `early`). `due_at` is that time; the schedule goes on after it.
    Early,
    /// A monitor (`@always`) started again after its run ended.
    Restart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Waits for a free slot (`max_concurrent`).
    Queued,
    Running,
    /// Exit code 0.
    Succeeded,
    /// Another exit code, a signal, or the program could not start.
    Failed,
    /// Stopped after `timeout_secs`.
    TimedOut,
    /// Stopped by a person or an agent.
    Canceled,
    /// Not started: the job's previous run was still queued or running.
    Skipped,
}

impl RunStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, RunStatus::Queued | RunStatus::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    /// `<job id>.<number>`, unique in this data folder.
    pub id: String,
    pub job_id: String,
    pub trigger: Trigger,
    pub status: RunStatus,
    /// The scheduled time this run is for; none for a manual run.
    /// For an early run, a time that has not come yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<DateTime<FixedOffset>>,
    pub queued_at: DateTime<FixedOffset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<FixedOffset>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<FixedOffset>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Absolute path of the output file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// The size of the log file when the run ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_bytes: Option<u64>,
    /// Why it failed, was skipped or stopped.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// The command that opens the run's interactive console (tmux), while a
    /// claude job runs in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console: Option<String>,
    /// The agent's own session: the Claude Code session id (`claude
    /// --resume <id>` opens it), or the id of the Codex rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The tokens a claude or codex run used, read from its session file
    /// when it ended. None for a shell run, or when the file was not found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// What the job itself said about its work (`set_run_status`), apart
    /// from the exit code: an agent can end with code 0 and still report
    /// that the work failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<Reported>,
    /// What its processes used: CPU, memory, disk. Set when it ended; the
    /// samples over time are in `get_run_metrics`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
}

/// The environment variables that hold the id of the current run. The
/// daemon sets both; `LOCALCRON_RUN_ID` is the older name.
pub const RUN_ID_VARS: [&str; 2] = ["LOCALCRON_RUN_ID", "LOCAL_CRON_RUN_ID"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportedStatus {
    Success,
    Error,
}

impl ReportedStatus {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "success" => Ok(Self::Success),
            "error" => Ok(Self::Error),
            other => Err(format!("status {other:?}: use success or error")),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reported {
    pub status: ReportedStatus,
    /// One line for the user: what went wrong, or what was done.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub at: DateTime<FixedOffset>,
}
