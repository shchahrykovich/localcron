//! The scheduler and the runner. One lock holds all state; the scheduler
//! thread sleeps until the next due time, a deadline, or a change, so an idle
//! daemon uses no CPU. Each run has one thread that waits for its process.
//!
//! ```text
//! scheduler thread ─ due job ─► queue ─ free slot ─► run thread ─ spawn ─► process group
//!        ▲                                                │ wait
//!        └──────────── notify (job saved, run finished) ◄─┘
//! ```

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset, Local, Timelike};
use localcron_core::api::{
    self, AllowJobSecretsParams, ApiError, CancelRunResult, Config, ErrorCode, GetRunLogParams, GetRunLogResult, GetRunMetricsParams, GetRunMetricsResult, JobView, ListJobsResult, ListRunsParams,
    ListRunsResult, ListSecretsResult, MissingSecret, NextRun, PastApproval, PreviewScheduleParams, PreviewScheduleResult, RemoveJobResult,
    ListMessagesParams, ListMessagesResult, MessageIdsParams, MessagesChangedResult, RemoveSecretResult, RunJobParams, SecretInfo, SecretState,
    SendMessageParams, SetConfigParams, SetJobParams, SetJobResult, SetRunStatusParams, SetSecretParams, SetSecretResult, StatusResult,
};
use localcron_core::icon;
use localcron_core::instance::Instance;
use localcron_core::job::{Job, JobKind, SecretScope};
use localcron_core::message::{self, Message};
use localcron_core::metrics::{self, Resources};
use localcron_core::monitor::{MonitorState, MonitorView, Next};
use localcron_core::paths::Paths;
use localcron_core::run::{self as run_ids, Reported, Run, RunStatus, Trigger};
use localcron_core::schedule::{self, Schedule};
use localcron_core::secret;

use crate::console::{self, Console, Pane, Turn};
use crate::procs::{self, Family};
use crate::log;
use crate::meter::Sampler;
use crate::peer::{AppCheck, Trust};
use crate::secrets::{Keychain, ReadError};
use crate::shellenv::ShellEnvCache;
use crate::usage;
use crate::store::{self, Grant, JobsFile, MessagesFile, RunsFile, SecretEntry, SecretsFile};

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The scheduler looks at the clock at least this often, so a Mac that wakes
/// from sleep or a changed clock is noticed within a minute.
const MAX_SLEEP: Duration = Duration::from_secs(60);
/// A due time older than this when the scheduler sees it is a catch-up run.
const LATE: chrono::Duration = chrono::Duration::seconds(90);
/// After SIGTERM, a run has this long to stop before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_LOG_BYTES: u64 = 64 * 1024;
/// The most runs `runs.json` keeps, whatever the space of their logs.
const MAX_RUNS: usize = 5000;
const MAX_LOG_BYTES: u64 = 1024 * 1024;

type ApiResult<T> = Result<T, ApiError>;

/// Whole seconds: easier to read, and every client parses them.
fn now() -> DateTime<FixedOffset> {
    let t = Local::now().fixed_offset();
    t.with_nanosecond(0).unwrap_or(t)
}

/// The local time in whole seconds, like `now`.
fn local_now() -> DateTime<Local> {
    let t = Local::now();
    t.with_nanosecond(0).unwrap_or(t)
}

/// `secs` from now, up to the next whole second: never sooner than asked.
fn local_after(secs: u64) -> DateTime<Local> {
    let t = Local::now() + chrono::Duration::seconds(secs.min(i64::MAX as u64 / 1000) as i64);
    match t.with_nanosecond(0) {
        Some(whole) if whole < t => whole + chrono::Duration::seconds(1),
        _ => t,
    }
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::Invalid, message)
}

fn internal(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::Internal, message)
}

fn not_found_job(id: &str) -> ApiError {
    ApiError::new(ErrorCode::NotFound, format!("no job {id:?}"))
}

struct Slot {
    job: Job,
    schedule: Schedule,
    /// For a monitor (`@always`): when it starts (again); None while its run
    /// runs, or when it is stopped. For a random job (`@random`): the time
    /// `choose_random` chose, kept in `jobs.json`; None while its run runs.
    next_due: Option<DateTime<Local>>,
    /// A monitor's restarts in a row (`monitor::Restart::decide`). Kept in
    /// memory only: a monitor starts fresh when the daemon starts.
    restarts: u32,
    /// Why a monitor does not start again by itself; empty when it does.
    stopped: String,
    /// A monitor starts again as soon as its current run ends, whatever its
    /// policy says: the job was saved or turned on during that run.
    restart_now: bool,
}

impl Slot {
    fn new(job: Job, schedule: Schedule, next_due: Option<DateTime<Local>>) -> Self {
        Slot { job, schedule, next_due, restarts: 0, stopped: String::new(), restart_now: false }
    }
}

struct Active {
    pid: Option<u32>,
    /// The run's processes, once its first one started.
    family: Option<Arc<Mutex<Family>>>,
    /// None: no time limit (a monitor's run).
    deadline: Option<Instant>,
    /// A monitor's run: it does not take one of the `max_concurrent` slots.
    monitor: bool,
    /// Set when the run is being stopped: why, and when SIGTERM was sent.
    stop: Option<(RunStatus, Option<Instant>)>,
    killed: bool,
}

struct State {
    jobs: BTreeMap<String, Slot>,
    /// Oldest first.
    runs: Vec<Run>,
    next_seq: u64,
    queue: VecDeque<String>,
    running: HashMap<String, Active>,
    config: Config,
    /// Names and descriptions; the values are in the Keychain.
    secrets: BTreeMap<String, SecretEntry>,
    /// By job id.
    grants: BTreeMap<String, Grant>,
    /// Messages from runs to the user, oldest first.
    messages: Vec<Message>,
    next_message_id: u64,
    stopping: bool,
}

pub struct Engine {
    pub paths: Paths,
    pub instance: Instance,
    started_at: DateTime<FixedOffset>,
    state: Mutex<State>,
    wake: Condvar,
    shell_env: ShellEnvCache,
    keychain: Keychain,
    pub app_check: AppCheck,
}

impl Engine {
    /// Reads the files. Runs that were queued or running when the daemon
    /// stopped are marked as failed: their processes are not ours any more.
    pub fn load(paths: Paths, instance: Instance) -> Arc<Self> {
        let (jobs_file, problem): (JobsFile, _) = store::load(&paths.jobs());
        problem.into_iter().for_each(|p| log!("{p}"));
        let (mut runs_file, problem): (RunsFile, _) = store::load(&paths.runs());
        problem.into_iter().for_each(|p| log!("{p}"));
        let (config, problem) = store::load_config(&paths.config());
        problem.into_iter().for_each(|p| log!("{p}"));
        let (secrets_file, problem): (SecretsFile, _) = store::load(&paths.secrets());
        problem.into_iter().for_each(|p| log!("{p}"));
        let (messages_file, problem): (MessagesFile, _) = store::load(&paths.messages());
        problem.into_iter().for_each(|p| log!("{p}"));
        let keychain = Keychain::for_instance(&instance);
        let app_check = AppCheck::for_this_daemon(&instance);

        let started = now();
        let mut lost = 0;
        let mut orphans = Vec::new();
        for run in runs_file.runs.iter_mut().filter(|r| !r.status.is_finished()) {
            if let (Some(pid), Some(at)) = (run.pid, run.started_at) {
                orphans.push((run.id.clone(), pid as i32, at));
            }
            run.status = RunStatus::Failed;
            run.ended_at.get_or_insert(started);
            run.message = "LocalCron stopped during this run".into();
            lost += 1;
        }
        if lost > 0 {
            log!("{lost} runs were unfinished when the daemon stopped");
        }
        if !orphans.is_empty() {
            let _ = std::thread::Builder::new().name("orphans".into()).spawn(move || stop_orphans(&orphans));
        }
        // Runs from before the log budget have no size yet.
        let mut measured = 0;
        for run in runs_file.runs.iter_mut().filter(|r| r.log_bytes.is_none()) {
            if let Some(path) = run.log.as_deref() {
                run.log_bytes = Some(file_size(path));
                measured += 1;
            }
        }

        let local_now = Local::now();
        let mut jobs = BTreeMap::new();
        for job in jobs_file.jobs {
            let schedule = match job.validate() {
                Ok(s) => s,
                Err(e) => {
                    log!("job {:?} is kept but never runs: {e}", job.id);
                    match Schedule::parse("0 0 31 2 *") {
                        Ok(never) => never,
                        Err(_) => continue,
                    }
                }
            };
            let last_due = runs_file.runs.iter().filter(|r| r.job_id == job.id).filter_map(|r| r.due_at).max();
            let next_due = if schedule.is_random() {
                // The time chosen before the daemon stopped. It is removed from
                // the file when a run takes it, so it is not run twice.
                jobs_file.chosen.get(&job.id).map(|t| t.with_timezone(&Local))
            } else {
                first_due(&job, &schedule, last_due.max(config.resumed_at), local_now)
            };
            jobs.insert(job.id.clone(), Slot::new(job, schedule, next_due));
        }
        let next_seq = runs_file.next_seq.max(1);
        let engine = Arc::new(Engine {
            paths,
            instance,
            started_at: started,
            state: Mutex::new(State {
                jobs,
                runs: runs_file.runs,
                next_seq,
                queue: VecDeque::new(),
                running: HashMap::new(),
                config,
                secrets: secrets_file.secrets.into_iter().map(|s| (s.name.clone(), s)).collect(),
                grants: secrets_file.grants.into_iter().map(|g| (g.job_id.clone(), g)).collect(),
                next_message_id: messages_file.next_id.max(messages_file.messages.iter().map(|m| m.id + 1).max().unwrap_or(1)),
                messages: messages_file.messages,
                stopping: false,
            }),
            wake: Condvar::new(),
            shell_env: ShellEnvCache::default(),
            keychain,
            app_check,
        });
        {
            let mut st = engine.lock();
            let before = st.runs.len();
            engine.prune(&mut st);
            if lost > 0 || measured > 0 || st.runs.len() != before {
                engine.save_runs(&st);
            }
        }
        engine
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // MARK: Scheduler

    /// The scheduler thread's body. Returns when `shutdown` is called.
    pub fn run_scheduler(self: &Arc<Self>) {
        let mut st = self.lock();
        loop {
            if st.stopping {
                return;
            }
            let wait = self.tick(&mut st);
            st = self.wake.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Wake the scheduler now: a job or the config changed, a run ended.
    fn notify(&self) {
        self.wake.notify_all();
    }

    /// Queue due jobs, start queued runs, stop late ones. Returns how long
    /// the scheduler may sleep.
    fn tick(self: &Arc<Self>, st: &mut State) -> Duration {
        let local_now = Local::now();
        let mut jobs_changed = false;
        let paused = st.config.paused;
        let due: Vec<(String, DateTime<Local>)> = st
            .jobs
            .values()
            .filter(|s| s.job.enabled)
            .filter_map(|s| s.next_due.filter(|d| *d <= local_now).map(|d| (s.job.id.clone(), d)))
            .collect();
        for (id, due_at) in due {
            let busy = st.runs.iter().any(|r| r.job_id == id && !r.status.is_finished());
            let Some(slot) = st.jobs.get_mut(&id) else { continue };
            if slot.schedule.is_always() {
                // While paused, the start waits; resume starts it.
                if paused {
                    continue;
                }
                slot.next_due = None;
                // A run of its own (Run Now) is still going: start again after it.
                if busy {
                    slot.restart_now = true;
                    continue;
                }
                let trigger = if slot.restarts > 0 { Trigger::Restart } else { Trigger::Schedule };
                self.enqueue(st, &id, trigger, None);
                continue;
            }
            let late = local_now - due_at > LATE;
            // None for a random job: its next time is chosen when this run ends.
            slot.next_due = slot.schedule.next_after(&local_now);
            if slot.schedule.is_once() {
                slot.job.enabled = false;
                jobs_changed = true;
            }
            jobs_changed |= slot.schedule.is_random();
            if paused {
                if slot.schedule.is_once() {
                    log!("job {id}: missed {due_at}, LocalCron is paused");
                }
                continue;
            }
            if late && !slot.job.catch_up {
                log!("job {id}: missed {due_at}, catch_up is off");
                continue;
            }
            let trigger = if late { Trigger::CatchUp } else { Trigger::Schedule };
            self.enqueue(st, &id, trigger, Some(due_at.fixed_offset()));
        }
        // A random job whose time did not start a run (paused, missed,
        // skipped) or whose run was canceled in the queue gets a new time.
        jobs_changed |= choose_all_random(st, local_now);
        if jobs_changed {
            let _ = self.save_jobs(st);
        }

        // A monitor's run starts at once and takes no slot: a monitor runs
        // all the time, and would hold its slot forever.
        let mut i = 0;
        while i < st.queue.len() {
            let monitor = self.is_monitor_run(st, &st.queue[i]);
            let busy = st.running.values().filter(|a| !a.monitor).count();
            if monitor || busy < st.config.max_concurrent as usize {
                let run_id = st.queue.remove(i).expect("i is in the queue");
                self.start(st, &run_id);
            } else {
                i += 1;
            }
        }

        let mut wait = MAX_SLEEP;
        let now_i = Instant::now();
        for (run_id, active) in st.running.iter_mut() {
            match active.stop {
                None if active.deadline.is_some_and(|d| now_i >= d) => {
                    log!("run {run_id}: timed out");
                    active.stop = Some((RunStatus::TimedOut, None));
                }
                _ => {}
            }
            if let Some((_, sent)) = active.stop {
                match (sent, &active.family) {
                    (None, Some(family)) => {
                        lock_family(family).signal(libc::SIGTERM);
                        active.stop = active.stop.map(|(s, _)| (s, Some(now_i)));
                        wait = wait.min(KILL_GRACE);
                    }
                    (Some(at), Some(family)) if !active.killed => {
                        let left = (at + KILL_GRACE).saturating_duration_since(now_i);
                        if left.is_zero() {
                            lock_family(family).signal(libc::SIGKILL);
                            active.killed = true;
                        } else {
                            wait = wait.min(left);
                        }
                    }
                    _ => {}
                }
            } else if let Some(deadline) = active.deadline {
                wait = wait.min(deadline.saturating_duration_since(now_i));
            }
        }
        // A monitor's start waits while paused: its time does not wake the scheduler.
        let waits = |s: &&Slot| s.job.enabled && !(paused && s.schedule.is_always());
        if let Some(next) = st.jobs.values().filter(waits).filter_map(|s| s.next_due).min() {
            let until = (next - Local::now()).to_std().unwrap_or(Duration::ZERO);
            wait = wait.min(until);
        }
        wait.max(Duration::from_millis(5))
    }

    /// The run belongs to a monitor (`@always`).
    fn is_monitor_run(&self, st: &State, run_id: &str) -> bool {
        st.jobs.get(run_job_id(run_id)).is_some_and(|s| s.schedule.is_always())
    }

    /// A new run for the job: queued, or skipped when the job already has one
    /// queued or running.
    fn enqueue(&self, st: &mut State, job_id: &str, trigger: Trigger, due_at: Option<DateTime<FixedOffset>>) -> Run {
        let id = format!("{job_id}.{}", st.next_seq);
        st.next_seq += 1;
        let mut run = Run {
            id,
            job_id: job_id.to_string(),
            trigger,
            status: RunStatus::Queued,
            due_at,
            queued_at: now(),
            started_at: None,
            ended_at: None,
            exit_code: None,
            pid: None,
            log: None,
            log_bytes: None,
            message: String::new(),
            console: None,
            session_id: None,
            usage: None,
            reported: None,
            resources: None,
        };
        if let Some(busy) = st.runs.iter().find(|r| r.job_id == job_id && !r.status.is_finished()) {
            run.status = RunStatus::Skipped;
            run.ended_at = Some(run.queued_at);
            run.message = format!("run {} was still {}", busy.id, if busy.status == RunStatus::Queued { "queued" } else { "running" });
            // An early run that does not start takes no time from the schedule.
            if trigger == Trigger::Early {
                run.due_at = None;
            }
            log!("run {}: skipped, {}", run.id, run.message);
        } else {
            st.queue.push_back(run.id.clone());
            log!("run {}: queued ({trigger:?})", run.id);
        }
        st.runs.push(run.clone());
        self.prune(st);
        self.save_runs(st);
        run
    }

    /// Mark the run as running and give it a thread.
    fn start(self: &Arc<Self>, st: &mut State, run_id: &str) {
        let Some((job, monitor)) =
            st.runs.iter().find(|r| r.id == run_id).and_then(|r| st.jobs.get(&r.job_id)).map(|s| (s.job.clone(), s.schedule.is_always()))
        else {
            return;
        };
        let log_path = self.paths.run_logs(&job.id).join(format!("{run_id}.log"));
        if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
            run.status = RunStatus::Running;
            run.started_at = Some(now());
            run.log = Some(log_path.to_string_lossy().into_owned());
        }
        st.running.insert(
            run_id.to_string(),
            Active {
                pid: None,
                family: None,
                deadline: (!monitor).then(|| Instant::now() + Duration::from_secs(job.timeout_secs)),
                monitor,
                stop: None,
                killed: false,
            },
        );
        self.save_runs(st);
        let engine = Arc::clone(self);
        let run_id = run_id.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("run-{run_id}"))
            .spawn(move || engine.execute(&run_id, &job, &log_path));
        if let Err(e) = spawned {
            log!("cannot start a thread for a run: {e}");
        }
    }

    /// The run thread: start the process, wait for it, record the end.
    fn execute(self: &Arc<Self>, run_id: &str, job: &Job, log_path: &Path) {
        let env = self.shell_env.get();
        // With tmux, a claude job runs in a console the user can open.
        let tmux = (job.kind == JobKind::Claude && console::find("claude", &env.path).is_some())
            .then(|| console::find("tmux", &env.path))
            .flatten();
        let command_line = if tmux.is_some() { job.console_command_line() } else { job.command_line(&env.shell) };
        let mut file = match open_log(log_path) {
            Ok(f) => f,
            Err(e) => return self.finish(run_id, None, format!("cannot open the log file {}: {e}", log_path.display())),
        };
        let _ = writeln!(file, "# {} run {run_id} started {}\n# in {}\n# {command_line}\n", self.instance, now().to_rfc3339(), job.dir);
        if !Path::new(&job.dir).is_dir() {
            return self.finish(run_id, None, format!("the folder {} does not exist", job.dir));
        }
        let secret_env = match self.read_secrets(job) {
            Ok(values) => values,
            Err(why) => return self.finish(run_id, None, why),
        };
        if !job.secret_env.is_empty() {
            let names: Vec<String> = job.secret_env.iter().map(|(var, name)| format!("{var} from {name}")).collect();
            let _ = writeln!(file, "# secrets: {}\n", names.join(", "));
        }
        // read_secrets gives the values in the order of secret_env.
        let values: Vec<(&str, &[u8])> =
            job.secret_env.values().map(String::as_str).zip(secret_env.iter().map(|(_, v)| v.as_bytes())).collect();
        let mut run_env: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), env.path.clone().into()),
            ("SHELL".into(), env.shell.clone().into()),
            ("LOCALCRON_JOB_ID".into(), job.id.clone().into()),
        ];
        run_env.extend(run_ids::RUN_ID_VARS.iter().map(|var| (OsString::from(var), OsString::from(run_id))));
        if std::env::var_os("LANG").is_none() {
            run_env.push(("LANG".into(), "en_US.UTF-8".into()));
        }
        run_env.extend(job.env.iter().map(|(k, v)| (k.into(), v.into())));
        run_env.extend(secret_env.iter().map(|(k, v)| (k.into(), v.clone())));

        if let Some(tmux) = tmux
            && let Some((code, message)) = self.run_in_console(run_id, job, log_path, &mut file, tmux, &run_env)
        {
            if let Err(e) = scrub_file(log_path, &values) {
                log!("run {run_id}: cannot hide the secrets in its log: {e}");
            }
            self.measure(run_id, job);
            return self.finish(run_id, code, message);
        }

        // A new id also after a console that did not start: that session may exist.
        let session = job.names_its_session().then(usage::new_session_id);
        let (program, args) = job.argv(&env.shell, session.as_deref());
        let (Ok(out), Ok(err)) = (file.try_clone(), file.try_clone()) else {
            return self.finish(run_id, None, "cannot share the log file with the process".into());
        };
        let mut command = Command::new(&program);
        command
            .args(&args)
            .current_dir(&job.dir)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .envs(run_env.iter().map(|(k, v)| (k, v)))
            // Its own process group: a stop reaches every process it starts.
            .process_group(0);
        crate::unblock_signals_in_child(&mut command);
        let spawned_at = Instant::now();
        let child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                let why = if e.kind() == std::io::ErrorKind::NotFound {
                    format!("{program} was not found in PATH {}", env.path)
                } else {
                    format!("cannot start {program}: {e}")
                };
                return self.finish(run_id, None, why);
            }
        };
        let pid = child.id();
        let family = Arc::new(Mutex::new(Family::new(pid as i32)));
        {
            let mut st = self.lock();
            if let Some(active) = st.running.get_mut(run_id) {
                active.pid = Some(pid);
                active.family = Some(Arc::clone(&family));
            }
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.pid = Some(pid);
                run.session_id = session;
            }
            self.save_runs(&st);
        }
        // A stop that came before the pid was known.
        self.notify();
        let sampler = Sampler::start(run_id, &family, &metrics::file_for(log_path), spawned_at);
        let status = procs::wait(pid as i32);
        let resources = sampler.and_then(|s| s.finish(status.as_ref().ok().map(|(_, ns)| *ns)));
        self.end_processes(run_id, &family, &mut file, resources);
        let status = status.map(|(s, _)| s);
        if let Err(e) = scrub_file(log_path, &values) {
            log!("run {run_id}: cannot hide the secrets in its log: {e}");
        }
        let message = match &status {
            Ok(s) => match (s.code(), s.signal()) {
                (Some(_), _) => String::new(),
                (None, Some(sig)) => format!("ended by signal {sig}"),
                _ => String::new(),
            },
            Err(e) => format!("cannot wait for the process: {e}"),
        };
        let code = status.ok().and_then(|s| s.code());
        self.measure(run_id, job);
        self.finish(run_id, code, message);
    }

    /// Read the tokens the run used from the agent's session file, without
    /// the state lock: the file may be large.
    fn measure(&self, run_id: &str, job: &Job) {
        let (session, started, taken) = {
            let st = self.lock();
            let Some(run) = st.runs.iter().find(|r| r.id == run_id) else { return };
            let taken: std::collections::HashSet<String> =
                st.runs.iter().filter(|r| r.id != run_id).filter_map(|r| r.session_id.clone()).collect();
            (run.session_id.clone(), run.started_at, taken)
        };
        let Some(found) = find_usage(job, session, started, Some(now()), &taken) else { return };
        let mut st = self.lock();
        if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
            run.session_id = Some(found.0);
            run.usage = Some(found.1);
        }
    }

    /// The tokens of finished claude and codex runs that have none yet: runs
    /// from before LocalCron read them, and runs that ended while the daemon
    /// stopped. On a thread of its own after `load`.
    pub fn measure_old_runs(&self) {
        let (todo, mut taken) = {
            let st = self.lock();
            let taken: std::collections::HashSet<String> = st.runs.iter().filter_map(|r| r.session_id.clone()).collect();
            let todo: Vec<(String, Job, Option<String>, _, _)> = st
                .runs
                .iter()
                .filter(|r| r.status.is_finished() && r.usage.is_none() && r.started_at.is_some())
                .filter_map(|r| {
                    let job = &st.jobs.get(&r.job_id)?.job;
                    (job.kind != JobKind::Shell).then(|| (r.id.clone(), job.clone(), r.session_id.clone(), r.started_at, r.ended_at))
                })
                .collect();
            (todo, taken)
        };
        let mut found = Vec::new();
        for (run_id, job, session, started, ended) in todo {
            if let Some((id, usage)) = find_usage(&job, session, started, ended, &taken) {
                taken.insert(id.clone());
                found.push((run_id, id, usage));
            }
        }
        if found.is_empty() {
            return;
        }
        let mut st = self.lock();
        let count = found.len();
        for (run_id, id, usage) in found {
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id && r.usage.is_none()) {
                run.session_id = Some(id);
                run.usage = Some(usage);
            }
        }
        self.save_runs(&st);
        drop(st);
        log!("read the tokens of {count} earlier runs");
        self.notify();
    }

    /// A claude job in a tmux console (see console.rs). None when claude did
    /// not start its work there: the caller runs it without a console.
    /// Otherwise the exit code and message for `finish`.
    fn run_in_console(
        &self,
        run_id: &str,
        job: &Job,
        log_path: &Path,
        file: &mut File,
        tmux: std::path::PathBuf,
        run_env: &[(OsString, OsString)],
    ) -> Option<(Option<i32>, String)> {
        let console = Console::new(tmux, &self.instance.cli(), &job.id);
        let events = log_path.with_extension("events");
        let _ = fs::remove_file(&events);
        let mut env = run_env.to_vec();
        env.push(("LOCALCRON_EVENTS".into(), events.clone().into()));
        let session = job.names_its_session().then(usage::new_session_id);
        let started_at = Instant::now();
        if let Err(e) = console.start(&job.console_argv(session.as_deref()), &job.dir, &env) {
            let _ = writeln!(file, "# no console: {e}\n");
            return None;
        }
        let attach = console.attach_command();
        let pid = console.pid();
        let family = pid.map(|p| Arc::new(Mutex::new(Family::new(p as i32))));
        {
            let mut st = self.lock();
            if let Some(active) = st.running.get_mut(run_id) {
                active.pid = pid;
                active.family = family.clone();
            }
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.pid = pid;
                run.console = Some(attach.clone());
                run.session_id = session;
            }
            self.save_runs(&st);
        }
        // A stop that came before the pid was known.
        self.notify();
        // claude is a child of the tmux server, not of the daemon: no wait4.
        let sampler = family.as_ref().and_then(|f| Sampler::start(run_id, f, &metrics::file_for(log_path), started_at));
        let _ = writeln!(file, "# in a console; open it with: {attach}\n");
        let grace = console::grace();
        // The turns already written about in the run log.
        let mut told = 0;
        let mut warned = false;
        let result = loop {
            std::thread::sleep(console::tick());
            let ev = console::events(&events);
            let (started, finished) = (ev.started, ev.turn.finished());
            if ev.stops > told && ev.turn != Turn::Working {
                told = ev.stops;
                match &ev.turn {
                    Turn::Waiting(tasks) => {
                        let _ = writeln!(
                            file,
                            "# {} claude ended a turn and waits for {} background task(s); the run goes on: {}\n",
                            now().to_rfc3339(),
                            tasks.len(),
                            tasks.join(", ")
                        );
                    }
                    Turn::DoneUnseen if !warned => {
                        warned = true;
                        let _ = writeln!(
                            file,
                            "# warning: this Claude Code does not tell {} about background agents (no background_tasks \
                             in the input of its Stop hook). The run ends when claude ends a turn, even when background \
                             agents still work; they stop with it.\n",
                            self.instance
                        );
                    }
                    _ => {}
                }
            }
            let stopping = self.lock().running.get(run_id).is_none_or(|a| a.stop.is_some());
            match console.pane() {
                Pane::Gone if started || stopping => break Some((None, "the console was closed".to_string())),
                Pane::Dead(status) if started || stopping => break Some((if finished { Some(0) } else { status }, String::new())),
                // Claude ended before it started: the run without a console says why.
                Pane::Gone | Pane::Dead(_) => break None,
                Pane::Alive if !started && !stopping && started_at.elapsed() > grace => break None,
                Pane::Alive if finished && !console.attached() => break Some((Some(0), String::new())),
                Pane::Alive => {}
            }
        };
        let resources = sampler.and_then(|s| s.finish(None));
        let screen = console.screen();
        console.close();
        let _ = fs::remove_file(&events);
        let _ = writeln!(file, "# the console at the end:\n{screen}\n");
        // Also when the run goes on without a console: nothing of this try may stay.
        if let Some(family) = &family {
            self.end_processes(run_id, family, file, resources.filter(|_| result.is_some()));
        }
        if result.is_none() {
            let _ = writeln!(
                file,
                "# Claude Code did not start its work in the console. A dialog may wait there, such as \"trust this \
                 folder?\": open the folder once in Claude Code and answer it. This run goes on without a console.\n"
            );
        }
        let mut st = self.lock();
        if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
            run.console = None;
        }
        self.save_runs(&st);
        result
    }

    /// After the run's first process ended: stop what it left running (see
    /// procs.rs), say so in the run log, and keep what its processes used.
    fn end_processes(&self, run_id: &str, family: &Mutex<Family>, file: &mut File, resources: Option<Resources>) {
        let left = procs::sweep(family, KILL_GRACE);
        if !left.is_empty() {
            let _ = writeln!(file, "\n# {} still running when the run ended, stopped: {}", left.len(), left.join(", "));
            log!("run {run_id}: stopped {} processes it left: {}", left.len(), left.join(", "));
        }
        if resources.is_some() {
            let mut st = self.lock();
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.resources = resources;
            }
        }
    }

    /// The values of the job's `secret_env`, read from the Keychain without
    /// the state lock. An error says which secret and the command that sets it.
    fn read_secrets(&self, job: &Job) -> Result<Vec<(String, std::ffi::OsString)>, String> {
        use std::os::unix::ffi::OsStringExt;
        if job.secret_env.is_empty() {
            return Ok(Vec::new());
        }
        if !Self::allowed(&self.lock(), job) {
            return Err(format!(
                "job {} may not read its secrets yet: the user allows it in the {} menu bar app (Jobs, Allow Secrets). \
                 A change to what the job runs needs a new approval",
                job.id, self.instance
            ));
        }
        let mut values = Vec::with_capacity(job.secret_env.len());
        for (var, name) in &job.secret_env {
            let command = secret::set_command(&self.instance, name);
            match self.keychain.get(name) {
                Ok(value) => values.push((var.clone(), std::ffi::OsString::from_vec(value))),
                Err(ReadError::Missing) => return Err(format!("secret {name} is not set: run {command} in a terminal")),
                Err(ReadError::Unreadable(why)) => {
                    return Err(format!("secret {name} cannot be read: {why}. Run {command} in a terminal to store it again"));
                }
            }
        }
        Ok(values)
    }

    /// Record the end of a run. `code` is None when the process never
    /// started or ended by a signal.
    fn finish(self: &Arc<Self>, run_id: &str, code: Option<i32>, message: String) {
        let mut st = self.lock();
        // shutdown has recorded the end already.
        if st.stopping {
            return;
        }
        let active = st.running.remove(run_id);
        let stop = active.and_then(|a| a.stop.map(|(s, _)| s));
        let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) else { return };
        run.ended_at = Some(now());
        run.exit_code = code;
        run.status = match (stop, code) {
            (Some(s), _) => s,
            (None, Some(0)) => RunStatus::Succeeded,
            _ => RunStatus::Failed,
        };
        run.message = match run.status {
            RunStatus::TimedOut => "stopped after timeout_secs".into(),
            RunStatus::Canceled if run.message.is_empty() => "canceled".into(),
            RunStatus::Canceled => run.message.clone(),
            _ => message,
        };
        let reported = run.reported.as_ref().map_or(String::new(), |r| {
            format!("\n# the job reported {}{}", r.status.word(), if r.note.is_empty() { String::new() } else { format!(": {}", r.note) })
        });
        let resources = run.resources.as_ref().map_or(String::new(), |r| format!("\n# resources: {}", metrics::describe(r)));
        let footer = format!(
            "\n# {} {:?} exit code {} {}{reported}{resources}\n",
            now().to_rfc3339(),
            run.status,
            code.map_or("none".into(), |c| c.to_string()),
            run.message
        );
        if let Some(path) = &run.log
            && let Ok(mut file) = OpenOptions::new().append(true).open(path)
        {
            let _ = file.write_all(footer.as_bytes());
        }
        run.log_bytes = run.log.as_deref().map(files_size);
        log!("run {run_id}: {:?} {}", run.status, run.message);
        let (job_id, trigger, queued_at) = (run.job_id.clone(), run.trigger, run.queued_at);
        if !st.jobs.contains_key(&job_id) {
            self.forget_job_runs(&mut st, &job_id);
        }
        // A one-off job is done after its time came. Only when it is still
        // the job that was queued: a change since then gave it a new time.
        let done = st.jobs.get(&job_id).is_some_and(|s| {
            s.schedule.is_once() && !s.job.enabled && trigger != Trigger::Manual && s.job.updated_at.is_none_or(|u| u <= queued_at)
        });
        if done {
            self.remove_done(&mut st, &job_id);
        }
        let line = self.after_monitor_run(&mut st, run_id).or_else(|| self.after_random_run(&mut st, &job_id));
        if let Some(line) = line
            && let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id)
            && let Some(path) = &run.log
        {
            if let Ok(mut file) = OpenOptions::new().append(true).open(path) {
                let _ = writeln!(file, "# {line}");
            }
            run.log_bytes = Some(files_size(path));
        }
        self.prune(&mut st);
        self.save_runs(&st);
        drop(st);
        self.notify();
    }

    /// A monitor's run ended: start it again, or stop, as its `restart`
    /// says. Returns a line for the end of the run log.
    fn after_monitor_run(&self, st: &mut State, run_id: &str) -> Option<String> {
        let run = st.runs.iter().find(|r| r.id == run_id).cloned()?;
        let slot = st.jobs.get_mut(&run.job_id).filter(|s| s.schedule.is_always())?;
        if !slot.job.enabled {
            slot.next_due = None;
            slot.restart_now = false;
            return None;
        }
        if std::mem::take(&mut slot.restart_now) {
            slot.restarts = 0;
            slot.stopped.clear();
            slot.next_due = Some(local_now());
            return Some("the monitor starts again now: the job was changed or turned on".into());
        }
        match slot.job.restart_policy().decide(&run, slot.restarts) {
            Next::Restart { after_secs, restarts } => {
                slot.restarts = restarts;
                slot.stopped.clear();
                slot.next_due = Some(local_after(after_secs));
                log!("job {}: starts again in {after_secs} s, restart {restarts} in a row", run.job_id);
                Some(format!("the monitor starts again in {after_secs} s (restart {restarts} in a row)"))
            }
            Next::Stop { why, gave_up } => {
                slot.next_due = None;
                slot.stopped = why.clone();
                log!("job {}: the monitor stopped: {why}", run.job_id);
                if gave_up {
                    self.tell_user_monitor_stopped(st, &run, &why);
                }
                Some(format!("the monitor stopped: {why}"))
            }
        }
    }

    /// A run of a random job (`@random`) ended: choose its next time now,
    /// from this end. Returns a line for the end of the run log.
    fn after_random_run(&self, st: &mut State, job_id: &str) -> Option<String> {
        let State { jobs, runs, .. } = &mut *st;
        let slot = jobs.get_mut(job_id).filter(|s| s.job.enabled)?;
        if !choose_random(slot, runs, Local::now()) {
            return None;
        }
        let next = slot.next_due?;
        let _ = self.save_jobs(st);
        Some(format!("the next run is at {}, chosen at random", next.format("%Y-%m-%d %H:%M")))
    }

    /// A message to the user: a monitor gave up after too many restarts.
    fn tell_user_monitor_stopped(&self, st: &mut State, run: &Run, why: &str) {
        let last = match run.exit_code {
            Some(code) => format!("exit code {code}"),
            None if run.message.is_empty() => "no exit code".to_string(),
            None => run.message.clone(),
        };
        let text = format!(
            "The monitor **{job}** stopped: {why}. Its last run ended with {last}. \
             Read its log, fix the cause, then start it again with Run Now (`{cli} run {job}`).",
            job = run.job_id,
            cli = self.instance.cli(),
        );
        let msg = Message { id: st.next_message_id, job_id: run.job_id.clone(), run_id: run.id.clone(), at: now(), text, read: false };
        st.next_message_id += 1;
        st.messages.push(msg);
        message::prune(&mut st.messages, message::MAX_KEPT);
        let _ = self.save_messages(st);
    }

    /// Keep the run logs within `log_budget_mb`: delete the oldest finished
    /// runs and their logs until the rest fits. The newest finished run of
    /// each job is always kept, also when it alone is larger. At most
    /// `MAX_RUNS` runs stay, so runs without a log cannot pile up.
    fn prune(&self, st: &mut State) {
        let budget = u64::from(st.config.log_budget_mb) * api::MB;
        let mut newest = std::collections::HashSet::new();
        let mut kept = vec![false; st.runs.len()];
        for (i, run) in st.runs.iter().enumerate().rev() {
            if run.status.is_finished() && st.jobs.contains_key(&run.job_id) && newest.insert(run.job_id.as_str()) {
                kept[i] = true;
            }
        }
        let mut bytes: u64 = st.runs.iter().filter(|r| r.status.is_finished()).filter_map(|r| r.log_bytes).sum();
        let mut count = st.runs.len();
        let mut gone = Vec::new();
        // Oldest first: runs are added as they are queued.
        for (i, run) in st.runs.iter().enumerate() {
            if bytes <= budget && count <= MAX_RUNS {
                break;
            }
            if kept[i] || !run.status.is_finished() {
                continue;
            }
            bytes -= run.log_bytes.unwrap_or(0);
            count -= 1;
            gone.push(i);
        }
        if gone.is_empty() {
            return;
        }
        for i in gone.into_iter().rev() {
            let run = st.runs.remove(i);
            if let Some(path) = run.log {
                let _ = fs::remove_file(metrics::file_for(Path::new(&path)));
                let _ = fs::remove_file(path);
            }
            if !st.runs.iter().any(|r| r.job_id == run.job_id) {
                let _ = fs::remove_dir_all(self.paths.run_logs(&run.job_id));
            }
        }
    }

    /// Remove a one-off job after its run. Unlike `remove_job`, its runs
    /// stay, so the output can still be read.
    fn remove_done(&self, st: &mut State, job_id: &str) {
        let Some(old) = st.jobs.remove(job_id) else { return };
        if self.save_jobs(st).is_err() {
            st.jobs.insert(job_id.to_string(), old);
            return;
        }
        if st.grants.remove(job_id).is_some() {
            let _ = self.save_secrets(st);
        }
        log!("job {job_id}: removed after its one run");
    }

    fn forget_job_runs(&self, st: &mut State, job_id: &str) {
        st.runs.retain(|r| r.job_id != job_id || !r.status.is_finished());
        if !st.runs.iter().any(|r| r.job_id == job_id) {
            let _ = fs::remove_dir_all(self.paths.run_logs(job_id));
        }
    }

    fn save_runs(&self, st: &State) {
        let file = RunsFile { version: 1, next_seq: st.next_seq, runs: st.runs.clone() };
        if let Err(e) = store::save(&self.paths.runs(), &file) {
            log!("cannot save {}: {e}", self.paths.runs().display());
        }
    }

    fn save_jobs(&self, st: &State) -> ApiResult<()> {
        let chosen = st
            .jobs
            .values()
            .filter(|s| s.schedule.is_random())
            .filter_map(|s| s.next_due.map(|at| (s.job.id.clone(), at.fixed_offset())))
            .collect();
        let file = JobsFile { version: 1, jobs: st.jobs.values().map(|s| s.job.clone()).collect(), chosen };
        store::save(&self.paths.jobs(), &file).map_err(|e| {
            log!("cannot save {}: {e}", self.paths.jobs().display());
            internal(format!("cannot save {}: {e}", self.paths.jobs().display()))
        })
    }

    /// Stop the scheduler and every running process. Runs end as canceled.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        st.stopping = true;
        let at = now();
        let running: Vec<(String, Option<Arc<Mutex<Family>>>)> = st.running.iter().map(|(id, a)| (id.clone(), a.family.clone())).collect();
        for (run_id, family) in running {
            if let Some(family) = family {
                lock_family(&family).signal(libc::SIGTERM);
            }
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.status = RunStatus::Canceled;
                run.ended_at = Some(at);
                run.message = "LocalCron stopped".into();
            }
        }
        for run in st.runs.iter_mut().filter(|r| r.status == RunStatus::Queued) {
            run.status = RunStatus::Canceled;
            run.ended_at = Some(at);
            run.message = "LocalCron stopped".into();
        }
        st.running.clear();
        st.queue.clear();
        self.save_runs(&st);
        drop(st);
        self.notify();
    }

    // MARK: API

    /// The user allowed the job, as it is now, to read its secrets.
    fn allowed(st: &State, job: &Job) -> bool {
        st.grants.get(&job.id).is_some_and(|g| g.scope == job.secret_scope())
    }

    fn view(&self, st: &State, slot: &Slot) -> JobView {
        let mut runs = st.runs.iter().filter(|r| r.job_id == slot.job.id);
        let secrets_allowed = (!slot.job.secret_env.is_empty()).then(|| Self::allowed(st, &slot.job));
        let allowed_before = if secrets_allowed == Some(false) {
            st.grants.get(&slot.job.id).and_then(|g| {
                SecretScope::parse(&g.scope).map(|job| PastApproval { allowed_at: g.allowed_at, job })
            })
        } else {
            None
        };
        let active = runs.clone().any(|r| !r.status.is_finished());
        let monitor = slot.schedule.is_always().then(|| {
            let (state, message) = if active {
                (MonitorState::Running, String::new())
            } else if !slot.job.enabled {
                (MonitorState::Off, String::new())
            } else if slot.next_due.is_some() {
                (MonitorState::Waiting, String::new())
            } else {
                let why = if slot.stopped.is_empty() { "it does not start again by itself" } else { slot.stopped.as_str() };
                (MonitorState::Stopped, why.to_string())
            };
            MonitorView { state, restarts: slot.restarts, message }
        });
        let schedule_text = if slot.schedule.is_always() {
            format!("{}, {}", slot.schedule.describe(), slot.job.restart_policy().describe())
        } else {
            slot.schedule.describe()
        };
        JobView {
            secrets_allowed,
            allowed_before,
            monitor,
            job: slot.job.clone(),
            schedule_text,
            next_run: slot.job.enabled.then_some(slot.next_due).flatten().map(|d| d.fixed_offset()),
            last_run: runs.clone().rfind(|r| r.status.is_finished()).cloned(),
            active_run: runs.rfind(|r| !r.status.is_finished()).cloned(),
        }
    }

    pub fn status(&self) -> StatusResult {
        let st = self.lock();
        let next = st
            .jobs
            .values()
            .filter(|s| s.job.enabled)
            .filter_map(|s| s.next_due.map(|d| (d, &s.job.id)))
            .min()
            .map(|(at, id)| NextRun { job_id: id.clone(), at: at.fixed_offset() });
        StatusResult {
            daemon_version: DAEMON_VERSION.into(),
            api_version: api::API_VERSION.into(),
            pid: std::process::id(),
            started_at: self.started_at,
            jobs: st.jobs.len(),
            enabled_jobs: st.jobs.values().filter(|s| s.job.enabled).count(),
            running: st.running.len(),
            queued: st.queue.len(),
            max_concurrent: st.config.max_concurrent,
            paused: st.config.paused,
            next,
            data_dir: self.paths.data.to_string_lossy().into_owned(),
            logs_dir: self.paths.logs.to_string_lossy().into_owned(),
            logs: Some(log_usage(&st)),
            unread_messages: unread(&st),
        }
    }

    pub fn list_jobs(&self) -> ListJobsResult {
        let st = self.lock();
        ListJobsResult { jobs: st.jobs.values().map(|s| self.view(&st, s)).collect() }
    }

    pub fn get_job(&self, id: &str) -> ApiResult<JobView> {
        let st = self.lock();
        st.jobs.get(id).map(|s| self.view(&st, s)).ok_or_else(|| not_found_job(id))
    }

    pub fn set_job(&self, params: SetJobParams) -> ApiResult<SetJobResult> {
        let mut job = params.job;
        // "" removes the icon; none keeps the old one when the job is replaced.
        let keep_icon = job.icon.is_none();
        job.icon = match job.icon.take().filter(|svg| !svg.trim().is_empty()) {
            Some(svg) => Some(icon::clean_svg(&svg).map_err(invalid)?),
            None => None,
        };
        let local_now = Local::now();
        job.schedule = schedule::resolve(&job.schedule, &local_now).map_err(|e| invalid(e.0))?;
        let schedule = job.validate().map_err(invalid)?;
        if !Path::new(&job.dir).is_dir() {
            return Err(invalid(format!("dir {} is not a folder", job.dir)));
        }
        let next_due = schedule.next_after(&local_now);
        if schedule.is_once() && next_due.is_none() && job.enabled {
            return Err(invalid(format!("{} is in the past", job.schedule)));
        }
        job.updated_at = Some(now());
        let mut st = self.lock();
        let created = !st.jobs.contains_key(&job.id);
        if !created && !params.replace {
            return Err(ApiError::new(
                ErrorCode::Exists,
                format!("job {:?} exists; give replace: true to change it, or choose another id", job.id),
            ));
        }
        if keep_icon && let Some(old) = st.jobs.get(&job.id) {
            job.icon = old.job.icon.clone();
            job.icon_colors = old.job.icon_colors;
        }
        // The same schedule keeps its times: a time an early run took, and
        // the time a random job has now.
        let next_due = match st.jobs.get(&job.id).filter(|s| s.job.schedule == job.schedule) {
            Some(old) => next_again(&st.runs, old, local_now),
            None => next_due,
        };
        let id = job.id.clone();
        let old = st.jobs.insert(id.clone(), Slot::new(job, schedule, next_due));
        // A new random job gets its first time now, so the reply has it.
        choose_all_random(&mut st, local_now);
        if let Err(e) = self.save_jobs(&st) {
            match old {
                Some(old) => st.jobs.insert(id, old),
                None => st.jobs.remove(&id),
            };
            return Err(e);
        }
        log!("job {id}: {}", if created { "added" } else { "changed" });
        self.monitor_saved(&mut st, &id, old.as_ref(), local_now);
        let view = self.view(&st, &st.jobs[&id]);
        let missing_secrets = view
            .job
            .secret_env
            .iter()
            .filter(|(_, name)| !st.secrets.contains_key(*name))
            .map(|(var, name)| MissingSecret { name: name.clone(), env: var.clone(), set_command: secret::set_command(&self.instance, name) })
            .collect();
        drop(st);
        self.notify();
        Ok(SetJobResult { job: view, created, missing_secrets })
    }

    /// After a save of the job: start a monitor, or stop the run of one
    /// whose command changed so that it starts again with the new one.
    fn monitor_saved(&self, st: &mut State, id: &str, old: Option<&Slot>, local_now: DateTime<Local>) {
        let busy = st.runs.iter().rfind(|r| r.job_id == id && !r.status.is_finished()).map(|r| r.id.clone());
        let Some(new) = st.jobs.get(id) else { return };
        let (new_monitor, new_scope, enabled) = (new.schedule.is_always(), new.job.secret_scope(), new.job.enabled);
        // The run of a monitor runs without a time limit: it stops when it
        // is no monitor's any more, or when what it runs changed.
        let mut stopped = false;
        if let (Some(run_id), Some(old)) = (&busy, old)
            && old.schedule.is_always()
            && (!new_monitor || !enabled || old.job.secret_scope() != new_scope)
        {
            stopped = Self::cancel_locked(st, run_id, "the job changed", false);
            if stopped {
                self.save_runs(st);
            }
        }
        if !new_monitor {
            return;
        }
        let same_run = busy.is_some() && !stopped && old.is_some_and(|o| o.schedule.is_always());
        let slot = st.jobs.get_mut(id).expect("the job was just saved");
        if same_run {
            // The run goes on; the new policy decides when it ends.
            slot.restarts = old.map_or(0, |o| o.restarts);
            return;
        }
        if !enabled {
            return;
        }
        if busy.is_some() {
            slot.restart_now = true;
        } else {
            slot.next_due = Some(local_now.with_nanosecond(0).unwrap_or(local_now));
        }
    }

    pub fn remove_job(&self, id: &str) -> ApiResult<RemoveJobResult> {
        let mut st = self.lock();
        let Some(old) = st.jobs.remove(id) else { return Ok(RemoveJobResult { removed: false }) };
        if let Err(e) = self.save_jobs(&st) {
            st.jobs.insert(id.to_string(), old);
            return Err(e);
        }
        let queued: Vec<String> =
            st.runs.iter().filter(|r| r.job_id == id && r.status == RunStatus::Queued).map(|r| r.id.clone()).collect();
        for run_id in queued {
            Self::cancel_locked(&mut st, &run_id, "the job was removed", false);
        }
        let running: Vec<String> = st.running.keys().filter(|r| run_job_id(r) == id).cloned().collect();
        for run_id in running {
            Self::cancel_locked(&mut st, &run_id, "the job was removed", false);
        }
        self.forget_job_runs(&mut st, id);
        self.save_runs(&st);
        if st.grants.remove(id).is_some() {
            let _ = self.save_secrets(&st);
        }
        log!("job {id}: removed");
        drop(st);
        self.notify();
        Ok(RemoveJobResult { removed: true })
    }

    pub fn set_job_enabled(&self, id: &str, enabled: bool) -> ApiResult<JobView> {
        let mut st = self.lock();
        let State { jobs, runs, .. } = &mut *st;
        let slot = jobs.get_mut(id).ok_or_else(|| not_found_job(id))?;
        let before = (slot.job.enabled, slot.job.updated_at, slot.next_due);
        if slot.job.enabled != enabled {
            let local_now = Local::now();
            let next_due = next_again(runs, slot, local_now);
            slot.job.enabled = enabled;
            slot.job.updated_at = Some(now());
            slot.next_due = next_due;
            if enabled {
                choose_random(slot, runs, local_now);
            }
            if let Err(e) = self.save_jobs(&st) {
                let slot = st.jobs.get_mut(id).expect("the job was just read");
                (slot.job.enabled, slot.job.updated_at, slot.next_due) = before;
                return Err(e);
            }
            log!("job {id}: {}", if enabled { "on" } else { "off" });
            if st.jobs[id].schedule.is_always() {
                self.monitor_turned(&mut st, id, enabled);
            }
        }
        let view = self.view(&st, &st.jobs[id]);
        drop(st);
        self.notify();
        Ok(view)
    }

    /// A monitor was turned on (it starts) or off (its run stops).
    fn monitor_turned(&self, st: &mut State, id: &str, enabled: bool) {
        let busy = st.runs.iter().rfind(|r| r.job_id == id && !r.status.is_finished()).map(|r| r.id.clone());
        let slot = st.jobs.get_mut(id).expect("the caller read the job");
        slot.restarts = 0;
        slot.stopped.clear();
        slot.restart_now = false;
        slot.next_due = (enabled && busy.is_none()).then(local_now);
        if !enabled
            && let Some(run_id) = busy
            && Self::cancel_locked(st, &run_id, "the job was turned off", false)
        {
            self.save_runs(st);
        }
    }

    /// A run more; with `early`, the next scheduled time runs now and does
    /// not run again at its time.
    pub fn run_job(&self, params: RunJobParams) -> ApiResult<Run> {
        let id = params.id.as_str();
        let mut st = self.lock();
        let slot = st.jobs.get(id).ok_or_else(|| not_found_job(id))?;
        if slot.schedule.is_always() {
            if params.early {
                return Err(invalid(format!("job {id:?} is a monitor (@always): it has no next time; run it without early to start it")));
            }
            // Run Now starts a stopped monitor again, with a fresh count.
            if !st.runs.iter().any(|r| r.job_id == id && !r.status.is_finished()) {
                let slot = st.jobs.get_mut(id).expect("the job was just read");
                slot.restarts = 0;
                slot.stopped.clear();
                slot.restart_now = false;
                slot.next_due = None;
            }
        }
        let slot = st.jobs.get(id).expect("the job was just read");
        if !params.early {
            let run = self.enqueue(&mut st, id, Trigger::Manual, None);
            drop(st);
            self.notify();
            return Ok(run);
        }
        let Some(due) = slot.job.enabled.then_some(slot.next_due).flatten() else {
            return Err(invalid(format!("job {id:?} has no next run to run early: it is off, or its one time has passed")));
        };
        let run = self.enqueue(&mut st, id, Trigger::Early, Some(due.fixed_offset()));
        if run.status == RunStatus::Queued {
            let slot = st.jobs.get_mut(id).expect("the job was just read");
            // None for a random job: its next time is chosen when this run ends.
            slot.next_due = slot.schedule.next_after(&due);
            if slot.schedule.is_once() {
                slot.job.enabled = false;
            }
            if slot.schedule.is_once() || slot.schedule.is_random() {
                let _ = self.save_jobs(&st);
            }
            log!("job {id}: {due} runs early; next {:?}", st.jobs[id].next_due);
        }
        drop(st);
        self.notify();
        Ok(run)
    }

    /// A queued run is removed from the queue; a running one gets SIGTERM
    /// from the scheduler, then SIGKILL. With `force` the scheduler sends
    /// SIGKILL at once, also to a run that is already stopping.
    fn cancel_locked(st: &mut State, run_id: &str, why: &str, force: bool) -> bool {
        if let Some(active) = st.running.get_mut(run_id) {
            let changed = match active.stop {
                None if force => {
                    active.stop = Some((RunStatus::Canceled, Some(grace_over())));
                    true
                }
                None => {
                    active.stop = Some((RunStatus::Canceled, None));
                    true
                }
                // A timed-out run stays timed out; it is only killed sooner.
                Some((status, _)) if force && !active.killed => {
                    active.stop = Some((status, Some(grace_over())));
                    true
                }
                Some(_) => false,
            };
            if changed && let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.message = why.into();
            }
            return changed;
        }
        if let Some(pos) = st.queue.iter().position(|r| r == run_id) {
            st.queue.remove(pos);
            if let Some(run) = st.runs.iter_mut().find(|r| r.id == run_id) {
                run.status = RunStatus::Canceled;
                run.ended_at = Some(now());
                run.message = why.into();
            }
            return true;
        }
        false
    }

    pub fn cancel_run(&self, run_id: &str, force: bool) -> ApiResult<CancelRunResult> {
        let mut st = self.lock();
        if !st.runs.iter().any(|r| r.id == run_id) {
            return Err(ApiError::new(ErrorCode::NotFound, format!("no run {run_id:?}")));
        }
        let canceled = Self::cancel_locked(&mut st, run_id, if force { "killed" } else { "canceled" }, force);
        if canceled {
            log!("run {run_id}: {}", if force { "kill" } else { "cancel" });
            self.save_runs(&st);
        }
        let run = st.runs.iter().find(|r| r.id == run_id).cloned().expect("checked above");
        drop(st);
        self.notify();
        Ok(CancelRunResult { canceled, run })
    }

    pub fn list_runs(&self, params: ListRunsParams) -> ListRunsResult {
        let st = self.lock();
        let limit = params.limit.unwrap_or(50);
        let runs = st
            .runs
            .iter()
            .rev()
            .filter(|r| params.job_id.as_deref().is_none_or(|id| r.job_id == id))
            .take(limit)
            .cloned()
            .collect();
        ListRunsResult { runs }
    }

    pub fn get_run_log(&self, params: GetRunLogParams) -> ApiResult<GetRunLogResult> {
        let run = {
            let st = self.lock();
            st.runs.iter().find(|r| r.id == params.run_id).cloned()
        }
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("no run {:?}", params.run_id)))?;
        let Some(path) = run.log.clone() else {
            return Ok(GetRunLogResult { run, text: String::new(), truncated: false, size: 0 });
        };
        let max = params.max_bytes.unwrap_or(DEFAULT_LOG_BYTES).clamp(1, MAX_LOG_BYTES);
        let (text, size) = read_tail(Path::new(&path), max).map_err(|e| internal(format!("cannot read {path}: {e}")))?;
        // The file is cleaned when the run ends; this covers a run in progress.
        let text = self.hide_secrets(&run.job_id, text);
        Ok(GetRunLogResult { truncated: size > text.len() as u64, run, text, size })
    }

    pub fn get_run_metrics(&self, params: GetRunMetricsParams) -> ApiResult<GetRunMetricsResult> {
        let run = {
            let st = self.lock();
            st.runs.iter().find(|r| r.id == params.run_id).cloned()
        }
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("no run {:?}", params.run_id)))?;
        let max = params.max_points.unwrap_or(metrics::DEFAULT_MAX_POINTS).clamp(1, metrics::MAX_POINTS);
        let samples = match run.log.as_deref().map(|l| metrics::file_for(Path::new(l))) {
            Some(path) => match fs::read_to_string(&path) {
                Ok(text) => metrics::downsample(&metrics::parse(&text), max),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(internal(format!("cannot read {}: {e}", path.display()))),
            },
            None => Vec::new(),
        };
        Ok(GetRunMetricsResult { run, interval_secs: metrics::INTERVAL_SECS, samples })
    }

    pub fn preview_schedule(&self, params: PreviewScheduleParams) -> ApiResult<PreviewScheduleResult> {
        let mut from = Local::now();
        let text = schedule::resolve(&params.schedule, &from).map_err(|e| invalid(e.0))?;
        let schedule = Schedule::parse(&text).map_err(|e| invalid(e.0))?;
        let mut next = Vec::new();
        for _ in 0..params.count.unwrap_or(5).clamp(1, 20) {
            let Some(t) = schedule.next_after(&from) else { break };
            next.push(t.fixed_offset());
            from = t;
        }
        Ok(PreviewScheduleResult { description: schedule.describe(), next })
    }

    pub fn get_config(&self) -> Config {
        self.lock().config.clone()
    }

    pub fn set_config(&self, params: SetConfigParams) -> ApiResult<Config> {
        let mut st = self.lock();
        let mut config = st.config.clone();
        if let Some(n) = params.max_concurrent {
            config.max_concurrent = n;
        }
        if let Some(n) = params.log_budget_mb {
            config.log_budget_mb = n;
        }
        let was_paused = st.config.paused;
        if let Some(paused) = params.paused {
            config.paused = paused;
            if was_paused && !paused {
                config.resumed_at = Some(now());
            }
        }
        config.validate().map_err(invalid)?;
        store::save(&self.paths.config(), &config).map_err(|e| internal(format!("cannot save the config: {e}")))?;
        let budget_changed = st.config.log_budget_mb != config.log_budget_mb;
        st.config = config.clone();
        if budget_changed {
            self.prune(&mut st);
            self.save_runs(&st);
        }
        match (was_paused, config.paused) {
            (false, true) => {
                let queued: Vec<String> = st
                    .runs
                    .iter()
                    .filter(|r| r.status == RunStatus::Queued && !matches!(r.trigger, Trigger::Manual | Trigger::Early))
                    .map(|r| r.id.clone())
                    .collect();
                for run_id in &queued {
                    Self::cancel_locked(&mut st, run_id, "LocalCron was paused", false);
                }
                self.save_runs(&st);
                log!("paused; {} queued runs canceled", queued.len());
            }
            (true, false) => {
                // Times that passed while paused are not caught up.
                let local_now = Local::now();
                let State { jobs, runs, .. } = &mut *st;
                // A monitor keeps its start: it waited for the resume.
                for slot in jobs.values_mut().filter(|s| !s.schedule.is_always()) {
                    slot.next_due = next_again(runs, slot, local_now);
                }
                log!("resumed");
            }
            _ => {}
        }
        drop(st);
        self.notify();
        Ok(config)
    }

    // MARK: Messages

    /// The run, when it is running now: only a run that works may send a
    /// message or report its status, so an old run cannot be changed.
    fn running_run<'a>(st: &'a mut State, run_id: &str) -> ApiResult<&'a mut Run> {
        let run = st
            .runs
            .iter_mut()
            .find(|r| r.id == run_id)
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("no run {run_id:?}")))?;
        if run.status != RunStatus::Running {
            return Err(invalid(format!("run {run_id} is not running: only a run that is running now can do this")));
        }
        Ok(run)
    }

    fn save_messages(&self, st: &State) -> ApiResult<()> {
        let file = MessagesFile { version: 1, next_id: st.next_message_id, messages: st.messages.clone() };
        store::save(&self.paths.messages(), &file).map_err(|e| {
            log!("cannot save {}: {e}", self.paths.messages().display());
            internal(format!("cannot save {}: {e}", self.paths.messages().display()))
        })
    }

    pub fn send_message(&self, params: SendMessageParams) -> ApiResult<Message> {
        let text = message::check_text(&params.text).map_err(invalid)?;
        let mut st = self.lock();
        let job_id = Self::running_run(&mut st, &params.run_id)?.job_id.clone();
        let sent = st.messages.iter().filter(|m| m.run_id == params.run_id).count();
        if sent >= message::MAX_PER_RUN {
            return Err(invalid(format!(
                "run {} has sent {sent} messages, the most one run may: messages are only for what the user must know; \
                 put the rest in one message or in the run's output",
                params.run_id
            )));
        }
        let msg = Message { id: st.next_message_id, job_id, run_id: params.run_id, at: now(), text, read: false };
        let before = (st.messages.clone(), st.next_message_id);
        st.next_message_id += 1;
        st.messages.push(msg.clone());
        message::prune(&mut st.messages, message::MAX_KEPT);
        if let Err(e) = self.save_messages(&st) {
            (st.messages, st.next_message_id) = before;
            return Err(e);
        }
        log!("run {}: message {} to the user", msg.run_id, msg.id);
        Ok(msg)
    }

    pub fn set_run_status(&self, params: SetRunStatusParams) -> ApiResult<Run> {
        let note = message::check_note(&params.note).map_err(invalid)?;
        let mut st = self.lock();
        let run = Self::running_run(&mut st, &params.run_id)?;
        run.reported = Some(Reported { status: params.status, note, at: now() });
        let run = run.clone();
        self.save_runs(&st);
        log!("run {}: reported {}", run.id, params.status.word());
        Ok(run)
    }

    pub fn list_messages(&self, params: ListMessagesParams) -> ListMessagesResult {
        let st = self.lock();
        let limit = params.limit.unwrap_or(100);
        ListMessagesResult { messages: st.messages.iter().rev().take(limit).cloned().collect(), unread: unread(&st) }
    }

    /// Without ids: every message.
    pub fn read_messages(&self, params: MessageIdsParams) -> ApiResult<MessagesChangedResult> {
        let mut st = self.lock();
        let wanted = |m: &Message| params.ids.as_ref().is_none_or(|ids| ids.contains(&m.id));
        let changed: Vec<u64> = st.messages.iter().filter(|m| !m.read && wanted(m)).map(|m| m.id).collect();
        if !changed.is_empty() {
            st.messages.iter_mut().filter(|m| changed.contains(&m.id)).for_each(|m| m.read = true);
            if let Err(e) = self.save_messages(&st) {
                st.messages.iter_mut().filter(|m| changed.contains(&m.id)).for_each(|m| m.read = false);
                return Err(e);
            }
        }
        Ok(MessagesChangedResult { changed: changed.len(), unread: unread(&st) })
    }

    /// Without ids: every message.
    pub fn remove_messages(&self, params: MessageIdsParams) -> ApiResult<MessagesChangedResult> {
        let mut st = self.lock();
        let before = st.messages.clone();
        st.messages.retain(|m| params.ids.as_ref().is_some_and(|ids| !ids.contains(&m.id)));
        let changed = before.len() - st.messages.len();
        if changed > 0
            && let Err(e) = self.save_messages(&st)
        {
            st.messages = before;
            return Err(e);
        }
        Ok(MessagesChangedResult { changed, unread: unread(&st) })
    }

    // MARK: Secrets

    fn save_secrets(&self, st: &State) -> ApiResult<()> {
        let file = SecretsFile { version: 1, secrets: st.secrets.values().cloned().collect(), grants: st.grants.values().cloned().collect() };
        store::save(&self.paths.secrets(), &file).map_err(|e| {
            log!("cannot save {}: {e}", self.paths.secrets().display());
            internal(format!("cannot save {}: {e}", self.paths.secrets().display()))
        })
    }

    fn used_by(st: &State, name: &str) -> Vec<String> {
        st.jobs.values().filter(|s| s.job.secret_env.values().any(|n| n == name)).map(|s| s.job.id.clone()).collect()
    }

    /// `state` from the Keychain; call it without the state lock.
    fn secret_info(&self, entry: &SecretEntry, used_by: Vec<String>) -> SecretInfo {
        let (state, message) = match self.keychain.get(&entry.name) {
            Ok(_) => (SecretState::Ok, String::new()),
            Err(ReadError::Missing) => (SecretState::Missing, "no value in the Keychain".to_string()),
            Err(ReadError::Unreadable(why)) => (SecretState::Unreadable, why),
        };
        SecretInfo {
            name: entry.name.clone(),
            description: entry.description.clone(),
            updated_at: entry.updated_at,
            state,
            message,
            used_by,
            set_command: secret::set_command(&self.instance, &entry.name),
        }
    }

    pub fn list_secrets(&self) -> ListSecretsResult {
        let entries: Vec<(SecretEntry, Vec<String>)> = {
            let st = self.lock();
            st.secrets.values().map(|e| (e.clone(), Self::used_by(&st, &e.name))).collect()
        };
        ListSecretsResult { secrets: entries.into_iter().map(|(e, used)| self.secret_info(&e, used)).collect() }
    }

    /// The value goes to the Keychain first: when that fails nothing changes.
    /// The value is never logged.
    pub fn set_secret(&self, params: SetSecretParams) -> ApiResult<SetSecretResult> {
        let name = params.name;
        secret::check_name(&name).map_err(invalid)?;
        if let Some(d) = &params.description {
            secret::check_description(d).map_err(invalid)?;
        }
        if let Some(value) = &params.value {
            secret::check_value(value).map_err(invalid)?;
        } else if !self.lock().secrets.contains_key(&name) {
            return Err(ApiError::new(ErrorCode::NotFound, format!("no secret {name:?}; give a value to make it")));
        }
        if let Some(value) = &params.value {
            self.keychain.set(&name, value.as_bytes()).map_err(|e| internal(format!("cannot store {name} in the Keychain: {e}")))?;
        }
        let mut st = self.lock();
        let old = st.secrets.get(&name).cloned();
        let created = old.is_none();
        let entry = SecretEntry {
            name: name.clone(),
            description: params.description.or_else(|| old.as_ref().map(|o| o.description.clone())).unwrap_or_default(),
            updated_at: if params.value.is_some() { now() } else { old.as_ref().map_or_else(now, |o| o.updated_at) },
        };
        st.secrets.insert(name.clone(), entry.clone());
        if let Err(e) = self.save_secrets(&st) {
            match old {
                Some(old) => st.secrets.insert(name, old),
                None => st.secrets.remove(&name),
            };
            return Err(e);
        }
        let used_by = Self::used_by(&st, &name);
        drop(st);
        log!("secret {name}: {}", if created { "added" } else if params.value.is_some() { "new value" } else { "new description" });
        Ok(SetSecretResult { secret: self.secret_info(&entry, used_by), created })
    }

    /// Only the menu bar app, after the user confirmed the job it sends.
    pub fn allow_job_secrets(&self, params: AllowJobSecretsParams, trust: &Trust) -> ApiResult<JobView> {
        if !trust.app {
            return Err(ApiError::new(
                ErrorCode::NotAllowed,
                format!("only the {} menu bar app can allow a job to read secrets, after the user confirms there", self.instance),
            ));
        }
        let id = params.job.id.clone();
        let seen = params.job.secret_scope();
        let mut st = self.lock();
        let slot = st.jobs.get(&id).ok_or_else(|| not_found_job(&id))?;
        // Compared by content, not by time: a change in the same second
        // must not pass.
        if slot.job.secret_scope() != seen {
            return Err(invalid(format!("job {id} changed after it was shown; look at it again")));
        }
        if slot.job.secret_env.is_empty() {
            return Err(invalid(format!("job {id} has no secret_env")));
        }
        let grant = Grant { job_id: id.clone(), scope: seen, allowed_at: now() };
        let old = st.grants.insert(id.clone(), grant);
        if let Err(e) = self.save_secrets(&st) {
            match old {
                Some(old) => st.grants.insert(id.clone(), old),
                None => st.grants.remove(&id),
            };
            return Err(e);
        }
        log!("job {id}: allowed to read its secrets");
        Ok(self.view(&st, &st.jobs[&id]))
    }

    /// Each value of the job's secrets in `text` becomes `<secret NAME>`.
    fn hide_secrets(&self, job_id: &str, text: String) -> String {
        let names: Vec<String> = self.lock().jobs.get(job_id).map(|s| s.job.secret_env.values().cloned().collect()).unwrap_or_default();
        let values: Vec<(String, Vec<u8>)> = names.into_iter().filter_map(|n| self.keychain.get(&n).ok().map(|v| (n, v))).collect();
        let pairs: Vec<(&str, &[u8])> = values.iter().map(|(n, v)| (n.as_str(), v.as_slice())).collect();
        String::from_utf8(hide(text.as_bytes(), &pairs)).unwrap_or(text)
    }

    pub fn remove_secret(&self, name: &str) -> ApiResult<RemoveSecretResult> {
        let mut st = self.lock();
        let old = st.secrets.remove(name);
        if old.is_some()
            && let Err(e) = self.save_secrets(&st)
        {
            st.secrets.insert(name.to_string(), old.expect("checked above"));
            return Err(e);
        }
        let used_by = Self::used_by(&st, name);
        drop(st);
        let had_value = self.keychain.delete(name).map_err(|e| internal(format!("cannot remove {name} from the Keychain: {e}")))?;
        let removed = old.is_some() || had_value;
        if removed {
            log!("secret {name}: removed");
        }
        Ok(RemoveSecretResult { removed, used_by })
    }
}

/// The processes that runs left when the daemon ended during them (a crash,
/// SIGKILL): their process groups, SIGTERM, then SIGKILL. Only processes
/// that started after their run did: a group id that is now another
/// program's is left alone. Children that left the group are not known any
/// more.
fn stop_orphans(runs: &[(String, i32, DateTime<FixedOffset>)]) {
    let of = |pgid: i32, since: &DateTime<FixedOffset>| -> Vec<i32> {
        let since = (since.timestamp().max(0) as u64).saturating_sub(1) * 1_000_000;
        procs::group(pgid).into_iter().filter(|p| procs::info(*p).is_some_and(|i| !i.zombie && i.started >= since)).collect()
    };
    let mut found = Vec::new();
    for (run_id, pgid, since) in runs {
        let pids = of(*pgid, since);
        if !pids.is_empty() {
            log!("run {run_id}: stopping {} processes it left when the daemon ended", pids.len());
            pids.iter().for_each(|p| procs::signal(*p, libc::SIGTERM));
            found.push((pgid, since));
        }
    }
    let start = Instant::now();
    while !found.is_empty() && start.elapsed() < KILL_GRACE {
        std::thread::sleep(Duration::from_millis(100));
        found.retain(|(pgid, since)| !of(**pgid, since).is_empty());
    }
    for (pgid, since) in found {
        of(*pgid, since).iter().for_each(|p| procs::signal(*p, libc::SIGKILL));
    }
}

/// The first due time after a start: the first time after the last run (or
/// the last change), so a time missed while the daemon was stopped is caught
/// up. Without catch_up, the first time from now.
fn first_due(job: &Job, schedule: &Schedule, last_due: Option<DateTime<FixedOffset>>, now: DateTime<Local>) -> Option<DateTime<Local>> {
    // A monitor starts with the daemon.
    if schedule.is_always() {
        return Some(now);
    }
    let base = [last_due, job.updated_at].into_iter().flatten().max().map(|t| t.with_timezone(&Local)).unwrap_or(now);
    let next = match schedule.next_after(&base.min(now)) {
        Some(t) if t <= now && !job.catch_up => schedule.next_after(&now),
        other => other,
    };
    // An early run took a time that may still be ahead.
    match last_due.map(|d| d.with_timezone(&Local)) {
        Some(taken) if next.is_some_and(|t| t <= taken) => schedule.next_after(&taken),
        _ => next,
    }
}

/// The next time after `now` that no early run took already.
fn next_free(runs: &[Run], job_id: &str, schedule: &Schedule, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let taken = runs.iter().filter(|r| r.job_id == job_id && r.trigger == Trigger::Early).filter_map(|r| r.due_at).max();
    let after = taken.map(|t| t.with_timezone(&Local)).filter(|t| *t > now).unwrap_or(now);
    schedule.next_after(&after)
}

/// The job's next time when its schedule did not change: it was turned on,
/// LocalCron was resumed, or the job was saved with the same schedule.
fn next_again(runs: &[Run], slot: &Slot, now: DateTime<Local>) -> Option<DateTime<Local>> {
    if slot.schedule.is_random() {
        // The time it has stays while it is ahead; `choose_random` gives a new one.
        return slot.next_due.filter(|at| *at > now);
    }
    next_free(runs, &slot.job.id, &slot.schedule, now)
}

/// A random number from 0 up to, not with, 1.
fn roll() -> f64 {
    // SAFETY: arc4random takes nothing and returns a number.
    f64::from(unsafe { libc::arc4random() }) / (f64::from(u32::MAX) + 1.0)
}

/// Give a random job (`@random`) that has no next time one. Not while a run
/// of its schedule is queued or running: the time is chosen when that run
/// ends, from its end. A run someone asked for (Run Now) is outside the
/// schedule: it does not count for the day, and no gap follows it. Returns
/// whether a time was chosen; the caller saves the jobs then.
fn choose_random(slot: &mut Slot, runs: &[Run], now: DateTime<Local>) -> bool {
    let Schedule::Random(random) = &slot.schedule else { return false };
    if slot.next_due.is_some() {
        return false;
    }
    let mine: Vec<&Run> = runs.iter().filter(|r| r.job_id == slot.job.id && r.due_at.is_some()).collect();
    if mine.iter().any(|r| !r.status.is_finished()) {
        return false;
    }
    // A run that was skipped or canceled in the queue never started.
    let ran = || mine.iter().filter_map(|r| r.started_at.map(|at| (at, r.ended_at)));
    let started: Vec<DateTime<Local>> = ran().map(|(at, _)| at.with_timezone(&Local)).collect();
    let last_end = ran().filter_map(|(_, end)| end).max().map(|end| end.with_timezone(&Local));
    slot.next_due = random.pick(&now, last_end.as_ref(), &started, roll());
    if let Some(next) = slot.next_due {
        log!("job {}: its next time is {}, chosen at random", slot.job.id, next.format("%Y-%m-%d %H:%M"));
    }
    slot.next_due.is_some()
}

/// `choose_random` for every job that is on.
fn choose_all_random(st: &mut State, now: DateTime<Local>) -> bool {
    let State { jobs, runs, .. } = st;
    let mut chosen = false;
    for slot in jobs.values_mut().filter(|s| s.job.enabled) {
        chosen |= choose_random(slot, runs, now);
    }
    chosen
}

/// A SIGTERM time so old that the scheduler sends SIGKILL at its next look.
/// The size of a file; 0 when it is gone.
/// The session and tokens of a claude or codex run. A claude run without a
/// session id is found by its time and prompt.
fn find_usage(
    job: &Job,
    session: Option<String>,
    started: Option<DateTime<FixedOffset>>,
    ended: Option<DateTime<FixedOffset>>,
    taken: &std::collections::HashSet<String>,
) -> Option<(String, localcron_core::usage::Usage)> {
    match job.kind {
        JobKind::Shell => None,
        JobKind::Claude => {
            let home = usage::claude_home(job);
            let session = match session {
                Some(id) => id,
                None => usage::find_claude_session(&home, job, started?, ended?, taken)?,
            };
            let found = usage::claude_session(&home, &job.dir, &session)?;
            Some((session, found))
        }
        JobKind::Codex => usage::codex_run(&usage::codex_home(job), &job.dir, started?, ended?, taken),
    }
}

fn file_size(path: &str) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

/// The log and the samples of a run: the log budget counts both.
fn files_size(log: &str) -> u64 {
    file_size(log) + fs::metadata(metrics::file_for(Path::new(log))).map_or(0, |m| m.len())
}

fn unread(st: &State) -> usize {
    st.messages.iter().filter(|m| !m.read).count()
}

/// The space of all run logs. A run that is still going has no
/// `log_bytes` yet: its file is measured now.
fn log_usage(st: &State) -> api::LogUsage {
    let mut by_job: BTreeMap<&str, u64> = BTreeMap::new();
    let mut files = 0;
    for run in &st.runs {
        let Some(path) = run.log.as_deref() else { continue };
        let bytes = if run.status.is_finished() { run.log_bytes.unwrap_or(0) } else { files_size(path) };
        files += 1;
        *by_job.entry(run.job_id.as_str()).or_default() += bytes;
    }
    let largest = by_job.iter().max_by_key(|(_, b)| **b).filter(|(_, b)| **b > 0);
    api::LogUsage {
        bytes: by_job.values().sum(),
        files,
        budget_bytes: u64::from(st.config.log_budget_mb) * api::MB,
        largest_job: largest.map(|(id, _)| id.to_string()),
        largest_job_bytes: largest.map_or(0, |(_, b)| *b),
    }
}

fn lock_family(family: &Mutex<Family>) -> MutexGuard<'_, Family> {
    family.lock().unwrap_or_else(|e| e.into_inner())
}

fn grace_over() -> Instant {
    let now = Instant::now();
    now.checked_sub(KILL_GRACE).unwrap_or(now)
}

/// `weekly-review.12` belongs to `weekly-review`.
fn run_job_id(run_id: &str) -> &str {
    run_id.rsplit_once('.').map_or(run_id, |(job, _)| job)
}

fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Values shorter than this are left alone: hiding "a" would change every
/// word. A token is much longer.
const MIN_HIDDEN: usize = 4;

/// Each value becomes `<secret NAME>`.
fn hide(text: &[u8], secrets: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = text.to_vec();
    for (name, value) in secrets.iter().filter(|(_, v)| v.len() >= MIN_HIDDEN) {
        let mark = format!("<secret {name}>").into_bytes();
        let mut next = Vec::with_capacity(out.len());
        let mut i = 0;
        while i < out.len() {
            if out[i..].starts_with(value) {
                next.extend_from_slice(&mark);
                i += value.len();
            } else {
                next.push(out[i]);
                i += 1;
            }
        }
        out = next;
    }
    out
}

/// A log longer than this is left as it is when the run ends.
const MAX_SCRUB: u64 = 64 * 1024 * 1024;

/// Hide the values in a finished run's log file.
fn scrub_file(path: &Path, secrets: &[(&str, &[u8])]) -> std::io::Result<()> {
    if secrets.is_empty() || fs::metadata(path)?.len() > MAX_SCRUB {
        return Ok(());
    }
    let text = fs::read(path)?;
    let clean = hide(&text, secrets);
    if clean != text {
        fs::write(path, clean)?;
    }
    Ok(())
}

/// The last `max` bytes of a file, as text, and the file's size.
fn read_tail(path: &Path, max: u64) -> std::io::Result<(String, u64)> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((String::new(), 0)),
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn job(schedule: &str, catch_up: bool, updated: &str) -> (Job, Schedule) {
        let job: Job = serde_json::from_value(serde_json::json!({
            "id": "a", "schedule": schedule, "kind": "shell", "command": "true", "dir": "/tmp",
            "catch_up": catch_up, "updated_at": updated,
        }))
        .unwrap();
        let s = job.validate().unwrap();
        (job, s)
    }

    fn local(s: &str) -> DateTime<Local> {
        Local.from_local_datetime(&chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()).unwrap()
    }

    #[test]
    fn missed_time_is_caught_up_once_after_a_restart() {
        // Saved Monday; Wednesday 09:00 passed while the Mac was off; it is Thursday now.
        let (j, s) = job("0 9 * * wed", true, &local("2026-10-26 10:00").fixed_offset().to_rfc3339());
        let due = first_due(&j, &s, None, local("2026-10-29 12:00")).unwrap();
        assert_eq!(due, local("2026-10-28 09:00"));
    }

    #[test]
    fn without_catch_up_the_next_time_is_after_now() {
        let (j, s) = job("0 9 * * wed", false, &local("2026-10-26 10:00").fixed_offset().to_rfc3339());
        let due = first_due(&j, &s, None, local("2026-10-29 12:00")).unwrap();
        assert_eq!(due, local("2026-11-04 09:00"));
    }

    #[test]
    fn a_time_already_run_is_not_run_again() {
        let (j, s) = job("0 9 * * wed", true, &local("2026-10-01 10:00").fixed_offset().to_rfc3339());
        let last = Some(local("2026-10-28 09:00").fixed_offset());
        let due = first_due(&j, &s, last, local("2026-10-29 12:00")).unwrap();
        assert_eq!(due, local("2026-11-04 09:00"));
    }

    #[test]
    fn a_time_an_early_run_took_is_not_run_after_a_restart() {
        let (j, s) = job("0 12 * * fri", true, &local("2026-10-01 10:00").fixed_offset().to_rfc3339());
        // Friday 12:00 ran early at 10:00; the daemon starts again at 11:00.
        let last = Some(local("2026-10-30 12:00").fixed_offset());
        let due = first_due(&j, &s, last, local("2026-10-30 11:00")).unwrap();
        assert_eq!(due, local("2026-11-06 12:00"));
    }

    #[test]
    fn a_time_missed_while_paused_is_not_caught_up() {
        let (j, s) = job("0 9 * * wed", true, &local("2026-10-26 10:00").fixed_offset().to_rfc3339());
        // Paused over Wednesday 09:00, resumed Thursday 08:00.
        let resumed = Some(local("2026-10-29 08:00").fixed_offset());
        let due = first_due(&j, &s, resumed, local("2026-10-29 12:00")).unwrap();
        assert_eq!(due, local("2026-11-04 09:00"));
    }

    #[test]
    fn values_are_hidden_and_short_ones_are_not() {
        let text = b"token=ghp_abc123 again ghp_abc123, a=x";
        let out = hide(text, &[("github-token", b"ghp_abc123"), ("short", b"x")]);
        assert_eq!(String::from_utf8(out).unwrap(), "token=<secret github-token> again <secret github-token>, a=x");
    }

    #[test]
    fn run_ids_name_their_job() {
        assert_eq!(run_job_id("weekly-review.12"), "weekly-review");
    }
}
