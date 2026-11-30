//! `localcron`: command-line tool and MCP server for the LocalCron daemon.

mod client;
mod help_page;
mod mcp;
mod secret_input;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, FixedOffset, Local};
use clap::{Args, Parser, Subcommand};
use localcron_core::api::{
    CancelRunParams, Config, Empty, GetRunLogParams, GetRunLogResult, GetRunMetricsParams, GetRunMetricsResult, IdParams, JobResult, JobView, ListJobsResult, ListMessagesParams,
    ListMessagesResult, ListRunsParams, ListRunsResult, ListSecretsResult, MessageResult, NameParams, PreviewScheduleParams,
    PreviewScheduleResult, RemoveSecretResult, RunJobParams, RunResult, SecretInfo, SecretState, SendMessageParams, SetConfigParams,
    SetJobEnabledParams, SetJobParams, SetJobResult, SetRunStatusParams, SetSecretParams, SetSecretResult, StatusResult,
};
use localcron_core::instance::Instance;
use localcron_core::job::{DEFAULT_TIMEOUT_SECS, Job, JobKind};
use localcron_core::monitor::{DEFAULT_DELAY_SECS, MonitorState, MonitorView, Restart, RestartOn};
use localcron_core::paths::Paths;
use localcron_core::run::{ReportedStatus, Run, RunStatus, Trigger};
use serde_json::Value;

#[derive(Parser)]
#[command(name = "localcron", version, about = "Run shell commands, Claude Code and Codex on a schedule.")]
struct Cli {
    /// Print the daemon's JSON reply.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
// Parsed once per process: the size of the add variant does not matter.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Daemon version, jobs, runs and the next run.
    Status,
    /// List the jobs.
    List,
    /// Show one job.
    Show { id: String },
    /// Add a job, or change it with --replace.
    Add(AddArgs),
    /// Remove a job and its run history.
    Remove { id: String },
    /// Turn a job on.
    Enable { id: String },
    /// Turn a job off: it keeps its settings but does not run.
    Disable { id: String },
    /// Run a job now.
    Run {
        id: String,
        /// Wait for the end, print the output, and exit with the run's exit code.
        #[arg(long)]
        wait: bool,
        /// Run the next scheduled time now: it does not run again at its time.
        #[arg(long)]
        early: bool,
    },
    /// Open the interactive console of a running claude job (needs tmux),
    /// to watch it and type into it. Leave it with Ctrl-B then D: the run
    /// goes on.
    Attach {
        /// A run id (weekly-review.12), or a job id for its running run.
        run: String,
    },
    /// Stop a queued or running run: SIGTERM, then SIGKILL after 10 s.
    Cancel {
        run_id: String,
        /// SIGKILL now, also when the run is already stopping.
        #[arg(long)]
        kill: bool,
    },
    /// Pause every schedule: no scheduled run starts until resume. `run` still works.
    Pause,
    /// Resume the schedules. Times missed while paused are not caught up.
    Resume,
    /// Recent runs, newest first.
    Runs {
        job_id: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// The output of a run.
    Log {
        run_id: String,
        /// At most this many bytes from the end.
        #[arg(long)]
        bytes: Option<u64>,
    },
    /// What a run's processes used over time: CPU, memory, disk.
    Metrics {
        run_id: String,
        /// At most this many rows: a long run's samples are joined.
        #[arg(long, default_value_t = 60)]
        rows: usize,
    },
    /// The next times of a schedule: localcron next "0 9 * * wed".
    Next {
        schedule: String,
        #[arg(long, default_value_t = 5)]
        count: usize,
    },
    /// Show or change the settings.
    Config {
        /// Runs at the same time; more wait in a queue.
        #[arg(long)]
        max_concurrent: Option<u32>,
        /// The space for run logs, in MB. Over it the oldest logs are
        /// deleted; the newest run of each job is always kept.
        #[arg(long)]
        log_budget_mb: Option<u32>,
    },
    /// From inside a run: send the user a message, shown in the menu bar
    /// app. Only for what the user must know or do; a run sends at most 3.
    /// The text is Markdown: headings, lists, tables, code and links.
    Message {
        text: String,
        /// The run. Default: $LOCALCRON_RUN_ID, which every run has.
        #[arg(long)]
        run: Option<String>,
    },
    /// From inside a run: say how its work went, apart from the exit code.
    Report {
        /// success or error.
        status: String,
        /// One line for the user: what went wrong, or what was done.
        #[arg(long)]
        note: Option<String>,
        /// The run. Default: $LOCALCRON_RUN_ID, which every run has.
        #[arg(long)]
        run: Option<String>,
    },
    /// Messages from runs, newest first.
    Messages {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Values for jobs, such as API tokens, kept in the macOS Keychain.
    #[command(subcommand)]
    Secret(SecretCommand),
    /// The MCP server for coding agents, over stdio.
    Mcp,
    /// Print the note for Claude Code and Codex.
    Guide,
    /// Print the note (used by the app build).
    #[command(hide = true)]
    Note,
    /// Print the help page as HTML (used by the app build).
    #[command(hide = true)]
    HelpPage,
}

#[derive(Subcommand)]
enum SecretCommand {
    /// Store a value in the Keychain. It is asked for with no echo, or read
    /// from stdin: `pbpaste | localcron secret set NAME`. There is no
    /// argument for it, so it never stays in the shell history.
    Set {
        /// Letters, digits, '.', '_' and '-': github-token.
        name: String,
        /// How to make a new value: where, which scopes, when it expires.
        #[arg(long)]
        description: Option<String>,
        /// The input is a file of settings: take the value at this path.
        /// .env: GH_TOKEN; JSON: services.github.token; INI:
        /// default.aws_secret_access_key. The secret keeps NAME.
        #[arg(long)]
        key: Option<String>,
        /// The file to read, with --key: a file, or a named pipe such as a
        /// 1Password Environments .env (read once). Without it, stdin.
        #[arg(long, requires = "key")]
        file: Option<PathBuf>,
        /// env, json or ini. Default: from the file's name (.json, .ini,
        /// .cfg, .conf, credentials, .npmrc), else env; env for stdin.
        #[arg(long, requires = "key")]
        format: Option<String>,
    },
    /// Change only the description.
    Describe { name: String, description: String },
    /// The secrets, without their values.
    List,
    /// Remove a secret and its value.
    Remove { name: String },
}

#[derive(Args)]
struct AddArgs {
    /// a-z, 0-9 and '-': weekly-deps-check.
    id: String,
    /// Cron in local time ("0 9 * * wed"), @daily, @weekly, once "@at 2026-11-05 09:00", once from now "@in 20m",
    /// @always: a monitor that runs all the time and starts again when its run ends, or random times:
    /// "@random 4/day gap 3h" (4 runs a day, at least 3 hours apart), "@random 1/day 09:00-21:00".
    #[arg(long, short)]
    schedule: String,
    /// A shell command.
    #[arg(long, group = "what")]
    command: Option<String>,
    /// A Claude Code prompt: runs `claude -p <prompt>`.
    #[arg(long, group = "what")]
    claude: Option<String>,
    /// A Codex prompt: runs `codex exec <prompt>`.
    #[arg(long, group = "what")]
    codex: Option<String>,
    /// Working folder. Default: the current folder.
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long)]
    model: Option<String>,
    /// Claude only: acceptEdits, bypassPermissions, plan, …
    #[arg(long)]
    permission_mode: Option<String>,
    /// One more argument for claude or codex. Repeat it.
    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,
    /// NAME=VALUE. Repeat it.
    #[arg(long = "env")]
    env: Vec<String>,
    /// NAME=SECRET: the variable NAME gets the value of the secret SECRET.
    /// Repeat it. Set the value with `localcron secret set SECRET`.
    #[arg(long = "secret-env")]
    secret_env: Vec<String>,
    /// 90s, 30m, 2h. Default 1h. A monitor (@always) has no time limit.
    #[arg(long)]
    timeout: Option<String>,
    /// Monitor (@always): which ends start it again: always (default), failure or success.
    #[arg(long)]
    restart_on: Option<String>,
    /// Monitor: the most restarts in a row, then it stops and tells you. Default: no limit.
    #[arg(long)]
    max_restarts: Option<u32>,
    /// Monitor: the wait before a restart: 5s, 1m. Default 5s; it doubles with each restart in a row, up to 5 min.
    #[arg(long)]
    restart_delay: Option<String>,
    /// Monitor: an exit code that never starts it again. Repeat it.
    #[arg(long = "stop-code", allow_hyphen_values = true)]
    stop_codes: Vec<i32>,
    /// Do not run a time missed while the Mac slept.
    #[arg(long)]
    no_catch_up: bool,
    /// Save it turned off.
    #[arg(long)]
    disabled: bool,
    #[arg(long)]
    note: Option<String>,
    /// An SVG file, up to 64 KB: the job's icon in the menu bar app. The job
    /// keeps a copy without scripts and links. With --replace and no
    /// --icon, the old icon stays; --icon "" removes it.
    #[arg(long)]
    icon: Option<PathBuf>,
    /// Draw the icon in its own colors, not in the text color.
    #[arg(long)]
    icon_colors: bool,
    /// Change the job if the id exists.
    #[arg(long)]
    replace: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let instance = match Instance::of_this_program() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("localcron: {e}");
            return ExitCode::from(2);
        }
    };
    let paths = Paths::from_env(&instance);
    match run(cli, &instance, &paths) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{}: {e:#}", instance.cli());
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, instance: &Instance, paths: &Paths) -> anyhow::Result<ExitCode> {
    let socket = paths.socket();
    let json = cli.json;
    let show = |value: &Value| -> anyhow::Result<()> {
        println!("{}", serde_json::to_string_pretty(value)?);
        Ok(())
    };
    let call = |method: &str, params: Value| client::call_value(&socket, "cli", method, params);
    match cli.command {
        Command::Mcp => {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            runtime.block_on(mcp::run(socket.clone(), instance.clone()))?;
        }
        Command::Note | Command::Guide => print!("{}", localcron_core::note::render(instance)),
        Command::HelpPage => print!("{}", help_page::render(instance)?),
        Command::Status => {
            let v = call("status", serde_json::to_value(Empty {})?)?;
            if json {
                show(&v)?;
            } else {
                let s: StatusResult = serde_json::from_value(v)?;
                println!("{} {} (pid {}), running since {}", instance.daemon_program(), s.daemon_version, s.pid, when(&s.started_at));
                println!("jobs: {} ({} on), running: {}, queued: {}, max at once: {}", s.jobs, s.enabled_jobs, s.running, s.queued, s.max_concurrent);
                if s.paused {
                    println!("paused: scheduled runs do not start ({} resume)", instance.cli());
                }
                if let Some(next) = s.next {
                    println!("next: {} {}", next.job_id, when(&next.at));
                }
                println!("data: {}\nlogs: {}", s.data_dir, s.logs_dir);
                if let Some(l) = s.logs {
                    let mb = |b: u64| b.div_ceil(localcron_core::api::MB);
                    println!("log space: {} MB of {} MB in {} files", mb(l.bytes), mb(l.budget_bytes), l.files);
                }
            }
        }
        Command::List => {
            let v = call("list_jobs", serde_json::to_value(Empty {})?)?;
            if json {
                show(&v)?;
            } else {
                let list: ListJobsResult = serde_json::from_value(v)?;
                if list.jobs.is_empty() {
                    println!("No jobs. Add one: {} add <id> --schedule \"0 9 * * wed\" --claude \"<prompt>\"", instance.cli());
                }
                for job in &list.jobs {
                    print_job_line(job);
                }
            }
        }
        Command::Show { id } => {
            let v = call("get_job", serde_json::to_value(IdParams { id })?)?;
            if json {
                show(&v)?;
            } else {
                print_job(&serde_json::from_value::<JobResult>(v)?.job);
            }
        }
        Command::Add(args) => {
            let replace = args.replace;
            let job = args.into_job()?;
            let v = call("set_job", serde_json::to_value(SetJobParams { job, replace })?)?;
            if json {
                show(&v)?;
            } else {
                let r: SetJobResult = serde_json::from_value(v)?;
                println!("{} {}", if r.created { "Added" } else { "Changed" }, r.job.job.id);
                print_job(&r.job);
                if !r.missing_secrets.is_empty() {
                    println!("\nNot set yet; its runs fail until you run:");
                    for m in &r.missing_secrets {
                        println!("  {}", m.set_command);
                    }
                }
            }
        }
        Command::Remove { id } => {
            let v = call("remove_job", serde_json::to_value(IdParams { id: id.clone() })?)?;
            if json {
                show(&v)?;
            } else if v["removed"] == true {
                println!("Removed {id}");
            } else {
                bail!("no job {id:?}");
            }
        }
        Command::Enable { id } => set_enabled(&call, &id, true, json)?,
        Command::Disable { id } => set_enabled(&call, &id, false, json)?,
        Command::Run { id, wait, early } => {
            let v = call("run_job", serde_json::to_value(RunJobParams { id, early })?)?;
            let run = serde_json::from_value::<RunResult>(v.clone())?.run;
            if !wait {
                if json {
                    show(&v)?;
                } else {
                    let early = run.due_at.as_ref().filter(|_| run.trigger == Trigger::Early);
                    let instead = early.map_or(String::new(), |t| format!(", instead of the run at {}", when(t)));
                    println!("{} {}{}{instead}", run.id, status_word(run.status), message_part(&run));
                }
                return Ok(ExitCode::SUCCESS);
            }
            if run.status == RunStatus::Skipped {
                bail!("{} was skipped: {}", run.id, run.message);
            }
            let done = wait_for_run(&socket, &run.id)?;
            let log: GetRunLogResult =
                client::call(&socket, "get_run_log", GetRunLogParams { run_id: done.id.clone(), max_bytes: Some(1024 * 1024) })?;
            print!("{}", log.text);
            if json {
                show(&serde_json::to_value(&done)?)?;
            }
            return Ok(match (done.status, done.exit_code) {
                (RunStatus::Succeeded, _) => ExitCode::SUCCESS,
                (_, Some(code)) if (1..=255).contains(&code) => ExitCode::from(code as u8),
                _ => ExitCode::FAILURE,
            });
        }
        Command::Attach { run } => {
            let runs: ListRunsResult = client::call(&socket, "list_runs", ListRunsParams { job_id: None, limit: Some(1000) })?;
            let found = runs.runs.iter().find(|r| r.id == run).or_else(|| runs.runs.iter().find(|r| r.job_id == run && !r.status.is_finished()));
            let Some(found) = found else { bail!("no run or running job {run:?}") };
            let Some(console) = &found.console else {
                bail!(
                    "{} has no console: it {}. A claude job gets one when tmux is installed (brew install tmux)",
                    found.id,
                    if found.status.is_finished() { "has ended" } else { "runs without one" }
                );
            };
            eprintln!("Console of {}. Leave it with Ctrl-B then D; the run goes on.", found.id);
            use std::os::unix::process::CommandExt;
            let e = std::process::Command::new("/bin/sh").arg("-c").arg(format!("exec {console}")).exec();
            bail!("cannot start tmux: {e}");
        }
        Command::Cancel { run_id, kill } => {
            let v = call("cancel_run", serde_json::to_value(CancelRunParams { run_id: run_id.clone(), force: kill })?)?;
            if json {
                show(&v)?;
            } else if v["canceled"] == true {
                println!("{} {run_id}", if kill { "Killing" } else { "Stopping" });
            } else if v["run"]["status"] == "running" {
                println!("{run_id} is already {}", if kill { "killed" } else { "stopping; --kill ends it now" });
            } else {
                println!("{run_id} has already ended");
            }
        }
        Command::Pause => set_paused(&call, instance, true, json)?,
        Command::Resume => set_paused(&call, instance, false, json)?,
        Command::Runs { job_id, limit } => {
            let v = call("list_runs", serde_json::to_value(ListRunsParams { job_id, limit: Some(limit) })?)?;
            if json {
                show(&v)?;
            } else {
                let list: ListRunsResult = serde_json::from_value(v)?;
                if list.runs.is_empty() {
                    println!("No runs yet.");
                }
                for run in &list.runs {
                    print_run_line(run);
                }
            }
        }
        Command::Log { run_id, bytes } => {
            let v = call("get_run_log", serde_json::to_value(GetRunLogParams { run_id, max_bytes: bytes })?)?;
            if json {
                show(&v)?;
            } else {
                let log: GetRunLogResult = serde_json::from_value(v)?;
                if log.truncated {
                    eprintln!("(the last {} of {} bytes)", log.text.len(), log.size);
                }
                print!("{}", log.text);
            }
        }
        Command::Metrics { run_id, rows } => {
            let v = call("get_run_metrics", serde_json::to_value(GetRunMetricsParams { run_id, max_points: Some(rows) })?)?;
            if json {
                show(&v)?;
            } else {
                let m: GetRunMetricsResult = serde_json::from_value(v)?;
                print!("{}", metrics_table(&m));
            }
        }
        Command::Next { schedule, count } => {
            let v = call("preview_schedule", serde_json::to_value(PreviewScheduleParams { schedule, count: Some(count) })?)?;
            if json {
                show(&v)?;
            } else {
                let p: PreviewScheduleResult = serde_json::from_value(v)?;
                println!("{}", p.description);
                for t in &p.next {
                    println!("  {}", when(t));
                }
                if p.next.is_empty() && p.description.contains("random") {
                    println!("  no list of times: the next time is chosen when a run ends");
                }
            }
        }
        Command::Secret(command) => secret(&call, instance, command, json)?,
        Command::Message { text, run } => {
            let run_id = mcp::current_run_id(run, |n| std::env::var(n).ok()).map_err(anyhow::Error::msg)?;
            let v = call("send_message", serde_json::to_value(SendMessageParams { run_id, text })?)?;
            if json {
                show(&v)?;
            } else {
                let m = serde_json::from_value::<MessageResult>(v)?.message;
                println!("Sent message {} from {}", m.id, m.run_id);
            }
        }
        Command::Report { status, note, run } => {
            let status = ReportedStatus::parse(status.trim()).map_err(anyhow::Error::msg)?;
            let run_id = mcp::current_run_id(run, |n| std::env::var(n).ok()).map_err(anyhow::Error::msg)?;
            let v = call("set_run_status", serde_json::to_value(SetRunStatusParams { run_id, status, note: note.unwrap_or_default() })?)?;
            if json {
                show(&v)?;
            } else {
                let run = serde_json::from_value::<RunResult>(v)?.run;
                println!("{} reported {}", run.id, status.word());
            }
        }
        Command::Messages { limit } => {
            let v = call("list_messages", serde_json::to_value(ListMessagesParams { limit: Some(limit) })?)?;
            if json {
                show(&v)?;
            } else {
                let list: ListMessagesResult = serde_json::from_value(v)?;
                if list.messages.is_empty() {
                    println!("No messages.");
                }
                for m in &list.messages {
                    println!("{} {} {}{}", when(&m.at), m.run_id, if m.read { "" } else { "(new) " }, m.text);
                }
            }
        }
        Command::Config { max_concurrent, log_budget_mb } => {
            let v = if max_concurrent.is_none() && log_budget_mb.is_none() {
                call("get_config", serde_json::to_value(Empty {})?)?
            } else {
                call("set_config", serde_json::to_value(SetConfigParams { max_concurrent, log_budget_mb, paused: None })?)?
            };
            if json {
                show(&v)?;
            } else {
                let c: Config = serde_json::from_value(v)?;
                println!("max_concurrent: {}\nlog_budget_mb: {}\npaused: {}", c.max_concurrent, c.log_budget_mb, c.paused);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn secret(
    call: &dyn Fn(&str, Value) -> Result<Value, client::ClientError>,
    instance: &Instance,
    command: SecretCommand,
    json: bool,
) -> anyhow::Result<()> {
    let show = |v: &Value| -> anyhow::Result<()> {
        println!("{}", serde_json::to_string_pretty(v)?);
        Ok(())
    };
    match command {
        SecretCommand::Set { name, description, key, file, format } => {
            localcron_core::secret::check_name(&name).map_err(anyhow::Error::msg)?;
            let value = match key {
                Some(key) => secret_input::read_from_file(&key, file.as_deref(), format.as_deref())?,
                None => secret_input::read_value(&name)?,
            };
            let v = call("set_secret", serde_json::to_value(SetSecretParams { name, value: Some(value), description })?)?;
            if json {
                return show(&v);
            }
            let r: SetSecretResult = serde_json::from_value(v)?;
            println!("{} {} in the Keychain.", if r.created { "Stored" } else { "Replaced" }, r.secret.name);
            if r.secret.description.is_empty() {
                println!("Add how to make a new one: {} secret describe {} \"<where, scopes, expiry>\"", instance.cli(), r.secret.name);
            }
            if !r.secret.used_by.is_empty() {
                println!("Used by: {}", r.secret.used_by.join(", "));
            }
        }
        SecretCommand::Describe { name, description } => {
            let v = call("set_secret", serde_json::to_value(SetSecretParams { name, value: None, description: Some(description) })?)?;
            if json {
                return show(&v);
            }
            print_secret(&serde_json::from_value::<SetSecretResult>(v)?.secret);
        }
        SecretCommand::List => {
            let v = call("list_secrets", serde_json::to_value(Empty {})?)?;
            if json {
                return show(&v);
            }
            let list: ListSecretsResult = serde_json::from_value(v)?;
            if list.secrets.is_empty() {
                println!("No secrets. Add one: {} secret set <name> --description \"<how to make a new one>\"", instance.cli());
            }
            for s in &list.secrets {
                print_secret(s);
            }
        }
        SecretCommand::Remove { name } => {
            let v = call("remove_secret", serde_json::to_value(NameParams { name: name.clone() })?)?;
            if json {
                return show(&v);
            }
            let r: RemoveSecretResult = serde_json::from_value(v)?;
            if !r.removed {
                bail!("no secret {name:?}");
            }
            println!("Removed {name}");
            if !r.used_by.is_empty() {
                println!("Still named by {}: their runs fail until it is set again.", r.used_by.join(", "));
            }
        }
    }
    Ok(())
}

fn print_secret(s: &SecretInfo) {
    let state = match s.state {
        SecretState::Ok => "ok".to_string(),
        SecretState::Missing => format!("missing: {}", s.message),
        SecretState::Unreadable => format!("cannot be read: {}", s.message),
    };
    let used = if s.used_by.is_empty() { String::new() } else { format!(", used by {}", s.used_by.join(", ")) };
    println!("{:<24} {state} (set {}{used})", s.name, when(&s.updated_at));
    if !s.description.is_empty() {
        println!("    {}", s.description);
    }
    if s.state != SecretState::Ok {
        println!("    set it again: {}", s.set_command);
    }
}

fn set_enabled(
    call: &dyn Fn(&str, Value) -> Result<Value, client::ClientError>,
    id: &str,
    enabled: bool,
    json: bool,
) -> anyhow::Result<()> {
    let v = call("set_job_enabled", serde_json::to_value(SetJobEnabledParams { id: id.into(), enabled })?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        let job = serde_json::from_value::<JobResult>(v)?.job;
        print_job_line(&job);
    }
    Ok(())
}

fn set_paused(
    call: &dyn Fn(&str, Value) -> Result<Value, client::ClientError>,
    instance: &Instance,
    paused: bool,
    json: bool,
) -> anyhow::Result<()> {
    let v = call("set_config", serde_json::to_value(SetConfigParams { paused: Some(paused), ..Default::default() })?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else if paused {
        println!("Paused: no scheduled run starts until {} resume.", instance.cli());
    } else {
        println!("Resumed. Times missed while paused are not caught up.");
    }
    Ok(())
}

fn wait_for_run(socket: &std::path::Path, run_id: &str) -> anyhow::Result<Run> {
    loop {
        let runs: ListRunsResult = client::call(socket, "list_runs", ListRunsParams { job_id: None, limit: Some(1000) })?;
        let run = runs.runs.into_iter().find(|r| r.id == run_id).with_context(|| format!("run {run_id} is gone"))?;
        if run.status.is_finished() {
            return Ok(run);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl AddArgs {
    fn into_job(self) -> anyhow::Result<Job> {
        let (kind, command, prompt) = match (self.command, self.claude, self.codex) {
            (Some(c), None, None) => (JobKind::Shell, Some(c), None),
            (None, Some(p), None) => (JobKind::Claude, None, Some(p)),
            (None, None, Some(p)) => (JobKind::Codex, None, Some(p)),
            _ => bail!("give one of --command, --claude or --codex"),
        };
        let dir = match self.dir {
            Some(d) => std::path::absolute(d)?,
            None => std::env::current_dir()?,
        };
        let mut env = BTreeMap::new();
        for pair in self.env {
            let (k, v) = pair.split_once('=').with_context(|| format!("--env {pair:?}: use NAME=VALUE"))?;
            env.insert(k.to_string(), v.to_string());
        }
        let mut secret_env = BTreeMap::new();
        for pair in self.secret_env {
            let (k, v) = pair.split_once('=').with_context(|| format!("--secret-env {pair:?}: use NAME=SECRET"))?;
            secret_env.insert(k.to_string(), v.to_string());
        }
        let icon = match &self.icon {
            Some(path) if path.as_os_str().is_empty() => Some(String::new()),
            Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("--icon {}: cannot read it as text", path.display()))?),
            None => None,
        };
        let timeout_secs = match self.timeout {
            Some(t) => parse_duration(&t)?,
            None => DEFAULT_TIMEOUT_SECS,
        };
        let restart = if self.restart_on.is_some() || self.max_restarts.is_some() || self.restart_delay.is_some() || !self.stop_codes.is_empty() {
            Some(Restart {
                on: self.restart_on.as_deref().map(RestartOn::parse).transpose().map_err(anyhow::Error::msg)?.unwrap_or_default(),
                max: self.max_restarts,
                delay_secs: match &self.restart_delay {
                    Some(d) => parse_duration(d)?,
                    None => DEFAULT_DELAY_SECS,
                },
                stop_codes: self.stop_codes,
            })
        } else {
            None
        };
        Ok(Job {
            id: self.id,
            schedule: self.schedule,
            kind,
            command,
            prompt,
            model: self.model,
            permission_mode: self.permission_mode,
            args: self.args,
            dir: dir.to_string_lossy().into_owned(),
            env,
            secret_env,
            timeout_secs,
            enabled: !self.disabled,
            catch_up: !self.no_catch_up,
            restart,
            note: self.note.unwrap_or_default(),
            icon,
            icon_colors: self.icon_colors,
            updated_at: None,
        })
    }
}

/// `90s`, `30m`, `2h`, or a number of seconds.
fn parse_duration(text: &str) -> anyhow::Result<u64> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => text.split_at(i),
        None => (text, "s"),
    };
    let n: u64 = number.parse().with_context(|| format!("{text:?}: use 90s, 30m or 2h"))?;
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => bail!("{text:?}: use 90s, 30m or 2h"),
    };
    Ok(n * factor)
}

fn when(t: &DateTime<FixedOffset>) -> String {
    t.with_timezone(&Local).format("%a %-d %b %H:%M").to_string()
}

fn status_word(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::TimedOut => "timed out",
        RunStatus::Canceled => "canceled",
        RunStatus::Skipped => "skipped",
    }
}

fn message_part(run: &Run) -> String {
    if run.message.is_empty() { String::new() } else { format!(": {}", run.message) }
}

fn print_job_line(job: &JobView) {
    let state = if let Some(m) = &job.monitor {
        monitor_state(m, job.next_run.as_ref())
    } else if !job.job.enabled {
        "off".to_string()
    } else if let Some(run) = &job.active_run {
        status_word(run.status).to_string()
    } else {
        job.next_run.as_ref().map_or("no next run".into(), |t| format!("next {}", when(t)))
    };
    let last = job.last_run.as_ref().map_or(String::new(), |r| format!(", last {}", status_word(r.status)));
    println!("{:<24} {:<7} {} ({state}{last})", job.job.id, job.job.kind_name(), job.schedule_text);
}

/// "running", "starts again Sun 29 Nov 12:00", "stopped: it failed …".
fn monitor_state(m: &MonitorView, next: Option<&DateTime<FixedOffset>>) -> String {
    match m.state {
        MonitorState::Running => "running".into(),
        MonitorState::Off => "off".into(),
        MonitorState::Waiting => next.map_or("starts again soon".into(), |t| format!("starts again {}", when_secs(t))),
        MonitorState::Stopped => format!("stopped: {}", m.message),
    }
}

fn when_secs(t: &DateTime<FixedOffset>) -> String {
    t.with_timezone(&Local).format("%a %-d %b %H:%M:%S").to_string()
}

fn print_job(job: &JobView) {
    let j = &job.job;
    println!("id:        {}", j.id);
    println!("schedule:  {} ({})", j.schedule, job.schedule_text);
    println!("enabled:   {}", j.enabled);
    if let Some(t) = &job.next_run {
        println!("next run:  {}", when(t));
    }
    println!("runs:      {}", j.command_line("$SHELL"));
    println!("in:        {}", j.dir);
    match &job.monitor {
        Some(m) => {
            let r = j.restart_policy();
            let codes = if r.stop_codes.is_empty() {
                String::new()
            } else {
                format!(", never after exit code {}", r.stop_codes.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", "))
            };
            println!("restart:   on {}, max {}, wait {} s{codes}", r.on.word(), r.max.map_or("no limit".into(), |m| m.to_string()), r.delay_secs);
            println!("monitor:   {} ({} restarts in a row)", monitor_state(m, job.next_run.as_ref()), m.restarts);
        }
        None => println!("timeout:   {} s, catch up: {}", j.timeout_secs, j.catch_up),
    }
    for (k, v) in &j.env {
        println!("env:       {k}={v}");
    }
    for (k, name) in &j.secret_env {
        println!("secret:    {k} from {name}");
    }
    if job.secrets_allowed == Some(false) {
        println!("secrets:   not allowed yet: allow this job in the menu bar app (Jobs, Allow Secrets)");
    }
    if !j.note.is_empty() {
        println!("note:      {}", j.note);
    }
    if let Some(r) = &job.active_run {
        println!("now:       {} {}", r.id, status_word(r.status));
    }
    if let Some(r) = &job.last_run {
        println!("last run:  {} {}{}", r.id, status_word(r.status), message_part(r));
    }
}

/// The sums, then one row per sample.
fn metrics_table(m: &GetRunMetricsResult) -> String {
    use localcron_core::metrics::{bytes, describe};
    let mut out = String::new();
    match &m.run.resources {
        Some(r) => out += &format!("{}: {}\n", m.run.id, describe(r)),
        None if m.run.status.is_finished() => out += &format!("{}: no measurements\n", m.run.id),
        None => out += &format!("{}: {}\n", m.run.id, status_word(m.run.status)),
    }
    if m.samples.is_empty() {
        return out;
    }
    out += &format!("{:>8} {:>7} {:>10} {:>10} {:>10} {:>6}\n", "time", "CPU", "memory", "read/s", "write/s", "procs");
    for s in &m.samples {
        let t = s.t.round() as u64;
        out += &format!(
            "{:>8} {:>6.0}% {:>10} {:>10} {:>10} {:>6}\n",
            format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60),
            s.cpu,
            bytes(s.mem),
            bytes(s.read as u64),
            bytes(s.write as u64),
            s.procs
        );
    }
    out
}

fn print_run_line(run: &Run) {
    let started = run.started_at.as_ref().or(Some(&run.queued_at)).map(when).unwrap_or_default();
    let took = match (&run.started_at, &run.ended_at) {
        (Some(a), Some(b)) => format!(" {}s", (*b - *a).num_seconds()),
        _ => String::new(),
    };
    let code = run.exit_code.map_or(String::new(), |c| format!(" exit {c}"));
    let reported = run.reported.as_ref().map_or(String::new(), |r| {
        format!(" reported {}{}", r.status.word(), if r.note.is_empty() { String::new() } else { format!(" ({})", r.note) })
    });
    let console = if run.console.is_some() { " (console: attach)" } else { "" };
    let tokens = run.usage.as_ref().map_or(String::new(), |u| {
        format!(" {} tokens ({} out)", localcron_core::usage::short(u.total()), localcron_core::usage::short(u.output_tokens))
    });
    println!("{:<30} {:<10} {started}{took}{code}{reported}{tokens}{}{console}", run.id, status_word(run.status), message_part(run));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_are_a_summary_and_a_table() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../api/examples/get_run_metrics.reply.json")).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let m: GetRunMetricsResult = serde_json::from_value(v["result"].clone()).unwrap();
        let table = metrics_table(&m);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "backup.1: CPU 4.5 s (peak 100%), memory peak 1.7 MB, disk read 0 B, written 0 B, peak 1 processes");
        assert_eq!(lines[1].split_whitespace().collect::<Vec<_>>(), ["time", "CPU", "memory", "read/s", "write/s", "procs"]);
        assert_eq!(lines[2].split_whitespace().collect::<Vec<_>>(), ["0:00:02", "100%", "1.7", "MB", "0", "B", "0", "B", "1"]);
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("5y").is_err());
    }
}
