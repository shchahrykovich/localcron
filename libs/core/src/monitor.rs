//! A monitor: a job with the schedule `@always`. It runs all the time; when
//! its run ends, the daemon starts it again as its `Restart` says.
//!
//! ```text
//! start ─► run ─ ends ─► decide ─ Restart { after } ─► wait ─► run …
//!                          └──── Stop { why } ─► stopped until Run Now, a save, or Turn On
//! ```

use serde::{Deserialize, Serialize};

use crate::run::{ReportedStatus, Run, RunStatus};

pub const DEFAULT_DELAY_SECS: u64 = 5;
pub const MAX_DELAY_SECS: u64 = 24 * 3600;
pub const MAX_RESTARTS: u32 = 1_000_000;
/// The wait doubles with each restart in a row, up to this (or up to
/// `delay_secs` when that is longer), so a program that ends at once does
/// not start thousands of runs a day.
pub const MAX_BACKOFF_SECS: u64 = 300;
/// A run that stayed up this long was healthy: the count of restarts in a
/// row starts again from zero, and so does the wait.
pub const STABLE_SECS: i64 = 60;

/// Which ends start the job again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartOn {
    /// Every end: a failure and a success.
    #[default]
    Always,
    /// Only a failure: an exit code other than 0, a signal, a program that
    /// could not start, or a run that reported an error.
    Failure,
    /// Only exit code 0.
    Success,
}

impl RestartOn {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "always" => Ok(Self::Always),
            "failure" => Ok(Self::Failure),
            "success" => Ok(Self::Success),
            other => Err(format!("restart on {other:?}: use always, failure or success")),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Failure => "failure",
            Self::Success => "success",
        }
    }
}

fn default_delay() -> u64 {
    DEFAULT_DELAY_SECS
}

fn is_default_delay(secs: &u64) -> bool {
    *secs == DEFAULT_DELAY_SECS
}

fn is_always(on: &RestartOn) -> bool {
    *on == RestartOn::Always
}

/// When a monitor starts again after its run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restart {
    #[serde(default, skip_serializing_if = "is_always")]
    pub on: RestartOn,
    /// The most restarts in a row; then the monitor stops and the user gets
    /// a message. None: no limit. A run that stays up `STABLE_SECS` resets
    /// the count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    /// The wait before the first restart in a row. It doubles with each
    /// further one, up to `MAX_BACKOFF_SECS`.
    #[serde(default = "default_delay", skip_serializing_if = "is_default_delay")]
    pub delay_secs: u64,
    /// Exit codes that never restart, whatever `on` says: a program can
    /// end with one of them to say "do not start me again".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_codes: Vec<i32>,
}

impl Default for Restart {
    fn default() -> Self {
        Self { on: RestartOn::Always, max: None, delay_secs: DEFAULT_DELAY_SECS, stop_codes: Vec::new() }
    }
}

/// What the daemon does after a monitor's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// Start again after `after_secs`. `restarts`: restarts in a row, with
    /// this one.
    Restart { after_secs: u64, restarts: u32 },
    /// Do not start again. `gave_up`: because of `max`; the user is told.
    Stop { why: String, gave_up: bool },
}

impl Restart {
    pub fn validate(&self) -> Result<(), String> {
        if self.delay_secs == 0 || self.delay_secs > MAX_DELAY_SECS {
            return Err(format!("restart delay_secs must be 1 to {MAX_DELAY_SECS} (1 day)"));
        }
        if self.max.is_some_and(|m| m > MAX_RESTARTS) {
            return Err(format!("restart max must be at most {MAX_RESTARTS}; leave it out for no limit"));
        }
        Ok(())
    }

    /// The wait before restart number `n` in a row (1 is the first).
    pub fn delay(&self, n: u32) -> u64 {
        let cap = MAX_BACKOFF_SECS.max(self.delay_secs);
        let doubled = self.delay_secs.saturating_mul(1u64.checked_shl(n.saturating_sub(1).min(32)).unwrap_or(u64::MAX));
        doubled.min(cap)
    }

    /// "restarted when it ends", "restarted when it fails, at most 5 times
    /// in a row".
    pub fn describe(&self) -> String {
        let when = match self.on {
            RestartOn::Always => "restarted when it ends",
            RestartOn::Failure => "restarted when it fails",
            RestartOn::Success => "restarted when it succeeds",
        };
        match self.max {
            Some(0) => "never restarted".to_string(),
            Some(m) => format!("{when}, at most {} in a row", times(m)),
            None => when.to_string(),
        }
    }

    /// After `run` ended. `restarts`: the restarts in a row before it.
    pub fn decide(&self, run: &Run, restarts: u32) -> Next {
        let stop = |why: String| Next::Stop { why, gave_up: false };
        if run.status == RunStatus::Canceled {
            return stop("its run was stopped".into());
        }
        if let Some(code) = run.exit_code.filter(|c| self.stop_codes.contains(c)) {
            return stop(format!("it ended with exit code {code}, one of restart.stop_codes"));
        }
        let failed = run.status != RunStatus::Succeeded || run.reported.as_ref().is_some_and(|r| r.status == ReportedStatus::Error);
        match (self.on, failed) {
            (RestartOn::Failure, false) => return stop("it succeeded, and it restarts on failure only".into()),
            (RestartOn::Success, true) => return stop("it failed, and it restarts on success only".into()),
            _ => {}
        }
        let up_secs = match (run.started_at, run.ended_at) {
            (Some(s), Some(e)) => (e - s).num_seconds(),
            _ => 0,
        };
        let before = if up_secs >= STABLE_SECS { 0 } else { restarts };
        if let Some(max) = self.max.filter(|m| before >= *m) {
            let why = format!("it was restarted {} in a row and ended again; restart.max is {max}", times(max));
            return Next::Stop { why, gave_up: true };
        }
        let n = before + 1;
        Next::Restart { after_secs: self.delay(n), restarts: n }
    }
}

/// "1 time", "5 times".
fn times(n: u32) -> String {
    if n == 1 { "1 time".to_string() } else { format!("{n} times") }
}

/// What a monitor is doing now, for `JobView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorState {
    /// Its run is running (or about to start).
    Running,
    /// Its run ended; it starts again at the job's `next_run`.
    Waiting,
    /// It does not start again by itself: `message` says why. Run Now, a
    /// save of the job, or Turn On starts it.
    Stopped,
    /// The job is off.
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorView {
    pub state: MonitorState,
    /// Restarts in a row since the last run that stayed up `STABLE_SECS`.
    #[serde(default)]
    pub restarts: u32,
    /// For `stopped`: why.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{Reported, Trigger};
    use chrono::{DateTime, Duration};

    fn run(status: RunStatus, code: Option<i32>, up_secs: i64) -> Run {
        let start: DateTime<chrono::FixedOffset> = "2026-11-29T10:00:00+00:00".parse().unwrap();
        Run {
            id: "web.1".into(),
            job_id: "web".into(),
            trigger: Trigger::Schedule,
            status,
            due_at: None,
            queued_at: start,
            started_at: Some(start),
            ended_at: Some(start + Duration::seconds(up_secs)),
            exit_code: code,
            pid: None,
            log: None,
            log_bytes: None,
            message: String::new(),
            console: None,
            session_id: None,
            usage: None,
            reported: None,
            resources: None,
        }
    }

    #[test]
    fn every_end_restarts_by_default_and_the_wait_doubles() {
        let r = Restart::default();
        assert_eq!(r.decide(&run(RunStatus::Failed, Some(1), 1), 0), Next::Restart { after_secs: 5, restarts: 1 });
        assert_eq!(r.decide(&run(RunStatus::Succeeded, Some(0), 1), 1), Next::Restart { after_secs: 10, restarts: 2 });
        assert_eq!(r.decide(&run(RunStatus::Failed, None, 1), 2), Next::Restart { after_secs: 20, restarts: 3 });
        assert_eq!(r.delay(7), 300, "the wait stops growing at MAX_BACKOFF_SECS");
        assert_eq!(r.delay(u32::MAX), 300);
        assert_eq!(Restart { delay_secs: 600, ..r }.delay(3), 600, "a delay longer than the cap stays as it is");
    }

    #[test]
    fn a_run_that_stayed_up_resets_the_count() {
        let r = Restart { max: Some(3), ..Restart::default() };
        assert_eq!(r.decide(&run(RunStatus::Failed, Some(1), STABLE_SECS), 3), Next::Restart { after_secs: 5, restarts: 1 });
    }

    #[test]
    fn max_restarts_in_a_row_then_it_gives_up() {
        let r = Restart { max: Some(2), ..Restart::default() };
        assert!(matches!(r.decide(&run(RunStatus::Failed, Some(1), 1), 1), Next::Restart { restarts: 2, .. }));
        match r.decide(&run(RunStatus::Failed, Some(1), 1), 2) {
            Next::Stop { why, gave_up: true } => assert!(why.contains("2 times in a row"), "{why}"),
            other => panic!("{other:?}"),
        }
        let never = Restart { max: Some(0), ..Restart::default() };
        assert!(matches!(never.decide(&run(RunStatus::Failed, Some(1), 1), 0), Next::Stop { gave_up: true, .. }));
    }

    #[test]
    fn on_failure_and_on_success() {
        let failure = Restart { on: RestartOn::Failure, ..Restart::default() };
        assert!(matches!(failure.decide(&run(RunStatus::Succeeded, Some(0), 1), 0), Next::Stop { gave_up: false, .. }));
        assert!(matches!(failure.decide(&run(RunStatus::Failed, Some(2), 1), 0), Next::Restart { .. }));
        let mut reported = run(RunStatus::Succeeded, Some(0), 1);
        reported.reported = Some(Reported { status: ReportedStatus::Error, note: String::new(), at: reported.queued_at });
        assert!(matches!(failure.decide(&reported, 0), Next::Restart { .. }), "a reported error is a failure");

        let success = Restart { on: RestartOn::Success, ..Restart::default() };
        assert!(matches!(success.decide(&run(RunStatus::Succeeded, Some(0), 1), 0), Next::Restart { .. }));
        assert!(matches!(success.decide(&run(RunStatus::Failed, Some(1), 1), 0), Next::Stop { gave_up: false, .. }));
    }

    #[test]
    fn a_stop_code_or_a_cancel_never_restarts() {
        let r = Restart { stop_codes: vec![3], ..Restart::default() };
        match r.decide(&run(RunStatus::Failed, Some(3), 1), 0) {
            Next::Stop { why, gave_up: false } => assert!(why.contains("exit code 3"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(r.decide(&run(RunStatus::Failed, Some(4), 1), 0), Next::Restart { .. }));
        assert!(matches!(r.decide(&run(RunStatus::Canceled, None, 1), 0), Next::Stop { gave_up: false, .. }));
    }

    #[test]
    fn validation_and_words() {
        assert!(Restart::default().validate().is_ok());
        assert!(Restart { delay_secs: 0, ..Restart::default() }.validate().unwrap_err().contains("delay_secs"));
        assert!(Restart { max: Some(MAX_RESTARTS + 1), ..Restart::default() }.validate().is_err());
        assert_eq!(Restart::default().describe(), "restarted when it ends");
        assert_eq!(Restart { on: RestartOn::Failure, max: Some(5), ..Restart::default() }.describe(), "restarted when it fails, at most 5 times in a row");
        assert_eq!(RestartOn::parse("failure"), Ok(RestartOn::Failure));
        assert!(RestartOn::parse("never").is_err());
    }

    #[test]
    fn json_leaves_out_the_defaults() {
        assert_eq!(serde_json::to_string(&Restart::default()).unwrap(), "{}");
        let r: Restart = serde_json::from_str(r#"{"on":"failure","max":3,"stop_codes":[2]}"#).unwrap();
        assert_eq!(r, Restart { on: RestartOn::Failure, max: Some(3), delay_secs: DEFAULT_DELAY_SECS, stop_codes: vec![2] });
    }
}
