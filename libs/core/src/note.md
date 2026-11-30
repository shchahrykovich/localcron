# {{APP}}

{{APP}} runs on this Mac. It runs jobs on a timer: a shell command, or a
Claude Code or Codex agent with a prompt, without a terminal. It is a small
daemon with a menu bar app; it starts at login and catches up on a run that
the Mac slept through. The {{APP}} menu bar app installed this note.

Use it when the user asks to do something later or again and again: "run the
dependency check every Wednesday", "every morning at 8, ask Claude to sum up
new issues", "tomorrow at 9, run the release script".

## Tools

The MCP server `{{CLI}}` has these tools. The CLI `{{CLI}}` does the same
(`{{CLI}} --help`).

- `add_job`: create a job. `replace: true` changes an existing one.
- `list_jobs`, `get_job`, `remove_job`, `enable_job`
- `run_job`: run now, outside the schedule. With `early: true` the run takes
  the place of the next scheduled run, which then does not run at its time.
  `cancel_run` stops it; `force: true` kills it at once.
- `set_paused`: pause or resume every schedule, only when the user asks.
  While paused no scheduled run starts; `run_job` still works.
- `list_runs`, `get_run_log`: status, exit code and output of past runs.
- `preview_schedule`: the next times of a schedule, and the schedule in words.
- `list_secrets`: the secrets jobs can use, without their values.
- `send_message`, `set_run_status`: only inside a scheduled run; see
  "Inside a run" below.

## How to add a job

1. Choose an `id` that says what the job does: `weekly-deps-check`.
2. Write the `schedule` in local time. Five cron fields
   `minute hour day-of-month month day-of-week`: `0 9 * * wed` is every
   Wednesday at 09:00, `30 8 * * mon-fri` is weekdays at 08:30, `*/30 * * * *`
   is every 30 minutes. `@daily`, `@weekly`, `@hourly` also work. Once:
   `@at 2026-11-05 09:00`, or a time from now: `@in 20m`, `@in 1h30m`,
   `@in 45s` (saved as `@at`). A job that runs once is removed after its
   run; the run and its log stay (`list_runs`, `get_run_log`). `@always`
   keeps a program running: see Monitors below. Random times:
   `@random 1/day` is once a day, `@random 4/day gap 3h` is 4 times a day
   with at least 3 hours from the end of a run to the start of the next,
   and `@random 4/day gap 3h 09:00-21:00` keeps the runs in that part of
   the day. LocalCron chooses the next time when a run ends: the job's
   `next_run` has it, and `preview_schedule` has no list of times. Call
   `preview_schedule` when you are not sure.
3. Choose the `kind`:
   - `claude`: `prompt` is the task. It runs `claude -p <prompt>` in `dir`.
     The run has no person to approve tools, so a tool that needs approval is
     refused. Give `permission_mode` (`acceptEdits`, `bypassPermissions`, …)
     or `args` such as `["--allowedTools", "Bash(git *) Read Edit"]` only when
     the user agrees to what the job may do. To run it with another Claude
     Code config folder (settings, login), give
     `env: {"CLAUDE_CONFIG_DIR": "/Users/me/.claude-work"}`, a full path;
     only when the user asks for one.
   - `codex`: `prompt` is the task. It runs `codex exec <prompt>` in `dir`.
   - `shell`: `command` runs with the user's shell in `dir`.

   A `claude` or `codex` job always gets a `model`: `opus`, `sonnet`, or
   the model the user names. Without it the run uses the model in the
   user's Claude Code or Codex settings, so every job changes model when
   the user changes that setting. Ask the user when they did not say which
   model.
4. A token or key the job needs goes in `secret_env`, never in `env` or the
   prompt: see Secrets below.
5. `dir` is the project folder. The MCP server uses your current folder when
   you leave it out. When the user wants an icon for the job, `icon` takes
   the text of an SVG drawing, up to 64 KB.
6. Tell the user the job id, the schedule in words (`schedule_text` in the
   reply) and the next run time (`next_run`).

The prompt of a scheduled agent must stand alone: the agent starts with no
memory of this conversation. Say what to do, where, and where to write the
result (a file, a pull request, a message). Say when the job should message
the user and what counts as an error (see "Inside a run").

## Inside a run

A job should just run. It speaks to the user only when needed. Each run has
its id in `LOCALCRON_RUN_ID`; the tools below and the CLI read it from there.

- `send_message` (`{{CLI}} message "TEXT"` in a shell): a message the user
  sees in the menu bar app, whose icon gets a dot until it is read. Only for
  what the user must know or do: a problem to fix, a decision, something that
  will break. Never for progress or a normal result. At most 3 per run,
  2000 characters each. The text is Markdown: `**bold**`, `- lists`,
  `| tables |`, `` `code` ``, `[links](https://…)`; a bare URL is a link, and
  a line break stays a line break.
- `set_run_status` (`{{CLI}} report error --note "…"`): `error` when the work
  was not done or went wrong, even if nothing crashed; `success` when it was
  done. The app shows a reported error as a failed run. Call it once, at the
  end.
- An agent whose MCP server does not see `LOCALCRON_RUN_ID` (Codex) reads it
  with `echo $LOCALCRON_RUN_ID` and gives it as `run_id`.

## Secrets

A job gets a secret, such as an API token, as an environment variable. The
value is kept in the macOS Keychain, never in the job, and runs read it with
nobody there.

- In `add_job`, `secret_env` maps a variable to a secret name:
  `{"GH_TOKEN": "github-token"}`. Use `env` only for values that are not
  secret. `list_secrets` shows the names that exist: reuse one when it fits.
- You never see or send a secret value. No tool takes or returns one.
- A job with `secret_env` gets its secrets only after the user allows it in
  the {{APP}} menu bar app (Jobs, Allow Secrets), with Touch ID or their
  password. The reply says `secrets_allowed: false` until then: tell the user.
  A change to what the job runs (command, prompt, model, permission_mode,
  args, folder, env, secret_env) needs a new approval; a new schedule does not. You cannot
  allow it yourself, by any tool or command.
- Run logs show a secret's value as `<secret NAME>`.
- When the reply has `missing_secrets`, give the user each `set_command` to
  run in their own terminal, with a description that says how to make a new
  value when this one expires or leaks: where, which scopes, the expiry.
  Write it as one line:
  `{{CLI}} secret set github-token --description "GitHub fine-grained token, repo shop, Contents read/write, github.com/settings/tokens, expires 2027-01-31"`.
  The command asks for the value with no echo. From the clipboard or a
  password manager: `pbpaste | {{CLI}} secret set github-token` or
  `op read "op://Private/GitHub/token" | {{CLI}} secret set github-token`.
- When the value is in a file of settings, the command takes it from there,
  and the secret may have another name. `--key` is the path in the file; the
  format comes from the file's name, or `--format env|json|ini`:
  `{{CLI}} secret set github-token --key GH_TOKEN --file .env` (also a
  1Password Environments `.env`, which is a named pipe),
  `{{CLI}} secret set github-token --key services.github.token --file config.json`,
  `{{CLI}} secret set aws-secret --key default.aws_secret_access_key --file ~/.aws/credentials`,
  or `cat .env | {{CLI}} secret set github-token --key GH_TOKEN`. It prints
  no value, so you may run it yourself when the user asks; never read the
  file yourself. Its errors list the keys that are there.
- Do not suggest running it with `!` in this chat, and never ask the user to
  paste the value here: the chat goes to the model provider. If the user
  pastes a secret anyway, do not use it; tell them it is now in the chat and
  that they should make a new one.
- The command has no argument for the value, so it never stays in the shell
  history. Do not invent one.
- A `claude` or `codex` job can read its own environment and send it to its
  model. Tell the user when a job of that kind gets a secret.
- A secret with state `unreadable` or `missing` (`list_secrets`), or a run
  that failed with "secret … is not set": give the user its `set_command`.
- `{{CLI}} secret describe NAME "<text>"` changes only the description;
  `{{CLI}} secret remove NAME` removes the secret.

## Monitors: keep a program running

A monitor is a job with the schedule `@always`: a dev server, a worker, a
watcher. LocalCron starts it when it is saved and when LocalCron starts,
and starts it again when its run ends. Its run has no time limit and does
not take one of the `max_concurrent` places.

- `restart_on`: which ends start it again: `always` (default), `failure`
  (exit code not 0, a signal, or `set_run_status` error) or `success`.
- `max_restarts`: the most restarts in a row; then it stops and the user
  gets a message. Default: no limit. A run that stays up 60 s resets the
  count.
- `restart_delay_secs`: the wait before a restart, default 5. It doubles
  with each restart in a row, up to 5 minutes.
- `stop_codes`: exit codes that never start it again, such as `[2]`.

`get_job` has `monitor`: `running`, `waiting` (it starts again at
`next_run`), `stopped` (with `message`: why) or `off`. `cancel_run` stops a
monitor until `run_job` starts it again; `enable_job` false stops its run.
A change to what it runs (command, prompt, folder, env) stops its run and
starts the new one.

## Runs

- At most `max_concurrent` runs at a time (default 2); others wait in a queue.
- A job never runs twice at the same time: a run that comes while the
  previous one is still queued or running is skipped.
- A run is stopped after `timeout_secs` (default 3600); a monitor's run is not.
- Output goes to a log file per run. Read it with `get_run_log`.
- A `claude` or `codex` run in `list_runs` has `usage`: the tokens it used
  (new input, cache write, cache read, output) and its `session_id`.
- A run ends with its first process. Every process it started that still
  runs then is stopped (SIGTERM, SIGKILL after 10 s), also one that left
  the process group; the log names them. A job must not start a server or
  daemon that should outlive the run: make it a monitor (`@always`).
- A finished run in `list_runs` has `resources`: CPU seconds, peak CPU,
  peak memory, disk read and written, peak process count. `{{CLI}} metrics
  RUN` shows them over time, a sample every 2 s.
- With tmux installed, a `claude` run works in a console the user can open
  and type into (`{{CLI}} attach JOB`, or `tmux -L {{CLI}}-JOB attach`
  without {{APP}}, or Open Terminal in the app). Its
  log gets the console's text at the end. Tell the user about it when they
  want to watch a run; suggest `brew install tmux` when they do not have it.
- Runs use the PATH of the user's login shell, so `claude`, `codex`, `node`
  and `git` are found as in a terminal.

The CLI cannot be found: ask the user to choose **Install Command Line Tool…**
in the {{APP}} menu.
