# LocalCron

LocalCron is a macOS menu bar app that runs jobs on a timer. A job is a shell
command, or a Claude Code or Codex agent with a prompt. It runs without a
terminal, on a cron schedule, in your project folder.

The main use: you ask Claude Code "every Wednesday at 9, check the
dependencies and open a pull request", and Claude adds the job through
LocalCron's MCP server. On Wednesday at 9, LocalCron starts
`claude -p "<prompt>"` in that folder and keeps the output.

## What it does

- Runs jobs on a cron schedule in local time (`0 9 * * wed`), or once:
  at a time (`@at 2026-11-05 09:00`) or after a delay (`@in 20m`). A job
  that runs once is removed after its run; the run and its log stay.
- Runs a job at random times (`@random 4/day gap 3h`): so many runs a day,
  at least that long apart. LocalCron chooses the next time when a run ends.
- Keeps a program running as a monitor (`@always`): it starts again when
  it ends, on every end, on failure only or on success only, with a wait
  that grows, at most N restarts in a row, and exit codes that stop it.
- Three kinds of job: `shell`, `claude` (`claude -p`), `codex` (`codex exec`).
- Controls the runs: at most N at the same time (default 2), a queue for the
  others, no second run of a job that is still running, a timeout per job,
  and Cancel, which stops the job and every process it started (SIGTERM,
  then SIGKILL after 10 s; **Kill Now** sends SIGKILL at once).
- Pause: **Pause All Jobs** (menu bar menu, window header, `localcron pause`)
  stops every schedule until you resume. Run Now still works. Times missed
  while paused are not caught up.
- The menu bar icon shows a pause sign while paused, and a yellow warning
  triangle while the last run of a job has failed or timed out.
- Catches up: a time the Mac slept through runs once when it wakes.
- Keeps the output of each run in a log file, and the last 20 runs per job.
- Small: the daemon sleeps until the next due time. It has no polling loop
  and no web server.

## Install

1. Download the newest `localcron-<version>.dmg` from
   [Releases](https://github.com/shchahrykovich/localcron/releases/latest).
2. Drag LocalCron to Applications and open it. A clock appears in the menu bar.
3. In its menu choose **Add to Claude Code** and/or **Add to Codex**. This:
   1. links the `localcron` command to `~/.local/bin/localcron`,
   2. registers the MCP server (`claude mcp add --scope user localcron …`, or a
      `[mcp_servers.localcron]` table in `~/.codex/config.toml`),
   3. links a short note into `~/.claude` (imported from `CLAUDE.md`) or
      `~/.codex` (named in `AGENTS.md`), so the agent knows when to use it.

The app updates itself from GitHub Releases. Updates come only from a
notarized image signed by the same team.

## Use it from Claude Code

Ask in plain words:

> Every Wednesday at 9:00, run Claude in this repo: check for outdated
> dependencies, update them on a branch, run the tests, and open a PR.

Claude calls `add_job` and tells you the schedule in words and the next run.
The MCP tools: `add_job`, `list_jobs`, `get_job`, `remove_job`, `enable_job`,
`run_job`, `cancel_run`, `list_runs`, `get_run_log`, `preview_schedule`,
`set_paused`, `status`.

A scheduled agent has no person to approve its tools. Without permission
options, `claude -p` refuses a tool that needs approval. Give a job
`permission_mode` (for example `acceptEdits`) or `args` such as
`["--allowedTools", "Read Edit Bash(git *)"]` only when you accept what the
job may do.

## Use it from the terminal

```
localcron add deps --schedule "0 9 * * wed" --claude "Update outdated dependencies and open a PR" --permission-mode acceptEdits
localcron add backup --schedule "30 2 * * *" --command "rsync -a ~/notes /Volumes/backup/"
localcron list
localcron run deps --wait
localcron runs deps
localcron log deps.3
localcron next "30 8 * * mon-fri"
localcron config --max-concurrent 3
```

The folder of a new job is the current folder (`--dir` changes it).

**Help** in the icon's menu opens a page with every command and the agent
instructions in your browser. Its **Copy as Markdown** button copies all of
it, to paste into an agent.

## Schedules

Five fields in local time: `minute hour day-of-month month day-of-week`.

| Schedule | Means |
|---|---|
| `0 9 * * wed` | Every Wednesday at 09:00 |
| `30 8 * * mon-fri` | Weekdays at 08:30 |
| `*/15 * * * *` | Every 15 minutes |
| `0 9,17 * * *` | At 09:00 and 17:00 |
| `0 0 1 * *` | The first day of each month at 00:00 |
| `@daily`, `@weekly`, `@hourly` | Short forms |
| `@at 2026-11-05 09:00` | Once |
| `@in 20m`, `@in 1h30m`, `@in 45s` | Once, that long from now (saved as `@at`) |
| `@random 1/day` | Once a day at a random time |
| `@random 4/day gap 3h` | 4 times a day at random times, at least 3 hours apart |
| `@random 4/day gap 3h 09:00-21:00` | The same, only between 09:00 and 21:00 |
| `@always` | A monitor: runs all the time, and starts again when its run ends |

When both day-of-month and day-of-week are set, a day matches if either one
matches, as in classic cron.

## Watch an agent run

With tmux installed (`brew install tmux`), every `claude` job runs in a real
Claude Code console that you can open while it works and type into: **Open
Terminal** in the app or its icon's menu (kitty when installed), `localcron
attach JOB`, or plain `tmux -L localcron-JOB attach` without LocalCron. Leave
with Ctrl-B, then D; the run goes on. Without tmux a claude job runs as
`claude -p`, as before.

## How runs get their environment

launchd starts the daemon with a short PATH, where `claude`, `codex` and
Homebrew tools are missing. Before a run, LocalCron asks your login shell for
its PATH (`$SHELL -l -i -c`), as editors do, and keeps it for 10 minutes. A
run also gets `LOCALCRON_JOB_ID`, its own id in `LOCALCRON_RUN_ID` (also as
`LOCAL_CRON_RUN_ID`), the job's own `env` and its secrets.

## Messages and status from a run

A job should just run. When something needs you, a run can say so:

- `localcron message "The backup disk is 95% full"` (or the MCP tool
  `send_message`): shown on the **Chat** page of the app window (click the
  menu bar icon), one channel per job, under the run that sent it. The menu bar icon gets a blue dot
  until you read it. A run sends at most 3 messages. The text is Markdown:
  headings, lists, tables, code and links.
- `localcron report error --note "3 files were not copied"` (or
  `set_run_status`): how the work went, apart from the exit code. A reported
  error shows as a failed run, also when the program ended with code 0.

Both take the run from `LOCALCRON_RUN_ID` and work only while it runs.

## Find anything with ⌘F

Press ⌘F on any page of the app window. A search field opens over the page,
as Spotlight does, and finds jobs (by name, prompt or command), runs (by id
or result), secrets, messages and pages. ↑ and ↓ choose, Return opens,
⌘Return opens the chat of a job or a run, Esc closes.

## Talk to the manager on the Chat page

Write in the box at the bottom of a channel on the **Chat** page, as in
Slack. The app starts the manager: the `claude` command you installed, the
same one claude jobs run, in a session of its own. It knows LocalCron, the
channel's job and its newest runs, works in the job's folder and has the
LocalCron MCP tools. Ask it why a run failed, to change the job's schedule
or prompt, or to run the job again.

- On a run, **Ask the manager** (the speech bubble, or the right-click menu)
  adds that run to your message.
- The LocalCron tools (`add_job`, `run_job`, `remove_job`, …) run without
  a question: the manager changes a job when you ask it to. Any other tool
  (Bash, Edit, …) waits for **Allow**, **Always Allow … Here** (for the rest
  of the conversation) or **Reject** in the chat, unless your Claude Code
  settings already allow it.
- Return sends; Option-Return starts a new line. The field in the header
  searches the channel.
- The ⇅ button beside "Jobs" sorts the jobs: by recent activity, last
  run, most runs, most messages or name.
- **New Conversation with the Manager** in the ··· menu starts a new session.
- It needs nothing more than Claude Code. It uses your Claude Code login,
  settings and default model. A new session
  reads your Claude Code setup (CLAUDE.md, MCP servers), so its first answer
  can take many cached tokens.

## Secrets

A token or a key goes in a secret, not in `env`: `env` is saved as plain
text in `jobs.json`.

```
localcron secret set github-token --description "Fine-grained token, repo shop, github.com/settings/tokens, expires 2027-01-31"
localcron add deploy --schedule "0 2 * * *" --command ./deploy.sh --secret-env GH_TOKEN=github-token
localcron secret list
```

Then allow the job in the menu bar app: Jobs, **Allow Secrets…**, with Touch
ID or your password. The **Secrets** tab and the job editor do the same
without a terminal.

- `secret set` asks for the value with no echo, or reads it from stdin:
  `pbpaste | localcron secret set github-token`, or from 1Password:
  `op read "op://Private/GitHub/token" | localcron secret set github-token`.
  There is no argument for the value, so it never stays in the shell history.
- From a file of settings: `--key PATH --file FILE` takes one value, and
  the secret keeps its own name. The format comes from the file's name, or
  `--format env|json|ini`: `--key GH_TOKEN --file .env`,
  `--key services.github.token --file config.json`,
  `--key default.aws_secret_access_key --file ~/.aws/credentials`. A file
  may be a named pipe (1Password Environments mounts `.env` files as pipes;
  it is read once), and `cat .env | localcron secret set NAME --key GH_TOKEN`
  reads a pipe.
- The daemon stores the value in your login keychain (service
  `dev.localcron.app.secrets`) and reads it when a run starts. macOS unlocks
  that keychain at login, so runs at night work with nobody there.
- The description says how to make a new value when this one expires or
  leaks. `secret describe NAME "<text>"` changes it.
- A job gets its secrets only after you allow it in the menu bar app. The
  daemon takes that approval only from the app (it checks the app's code
  signature), and the approval covers what the job runs: a new command,
  prompt, arguments, folder, env or secret list needs a new one. Without
  this, any program or agent that can write a job could write one that
  prints a secret.
- No reply or file of LocalCron has the value, and run logs show it as
  `<secret NAME>`. Agents name secrets in `secret_env`; they never see or
  send a value. When a secret is missing, the agent gives you the
  `localcron secret set …` command to run.
- A `claude` or `codex` job can read its environment and send it to its
  model: give such a job a token with narrow rights.
- A build signed ad hoc (from source) cannot read a value that another build
  stored: macOS ties the item to the program. `secret list` shows it as
  `unreadable`; run `secret set` again.

## Files

```
~/Library/Application Support/LocalCron/   jobs.json, runs.json, config.json, secrets.json (no values), daemon.sock
~/Library/Logs/LocalCron/                  daemon.log, runs/<job>/<run>.log
```

## Build from source

Needs Rust (see `rust-toolchain.toml`) and Xcode command line tools, macOS 14+
on Apple Silicon.

```
cargo test --workspace
swift test --package-path apps/menubar
scripts/install.sh --user --launch     # LocalCron-dev.app in ~/Applications, next to a release
```

`LocalCron-dev` has its own daemon, CLI (`localcron-dev`), folders and MCP
name, and an orange menu bar icon.

## License

MIT
