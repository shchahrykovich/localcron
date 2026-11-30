# {{APP}} help

{{APP}} runs jobs on this Mac on a timer: a shell command, or a Claude Code
or Codex agent with a prompt. It needs no open terminal. A small daemon starts
at login, runs each job at its time, and runs a time once that the Mac slept
through. You manage jobs in the menu bar app, with the `{{CLI}}` command, or
by asking a coding agent.

This page is also for agents: **Copy as Markdown** at the top copies all of
it, ready to paste into Claude Code, Codex or another agent.

This page is for version {{VERSION}}. The app updates itself (menu: **Check
for Updates…**); to download the newest version by hand, take the `.dmg` from
<https://github.com/shchahrykovich/localcron/releases/latest>. Source code
and issues: <https://github.com/shchahrykovich/localcron>.

## Set up

1. Open {{APP}}. Its clock icon is in the menu bar.
2. In the icon's menu choose **Install Command Line Tool…**. It links
   `{{CLI}}` into `~/.local/bin`. Check it in a new terminal: `{{CLI}} status`.
3. For agents, choose **Add to Claude Code…** or **Add to Codex…**:
   - Claude Code: it links `~/.claude/{{APP}}.md` (the agent instructions
     below), adds `@{{APP}}.md` to `~/.claude/CLAUDE.md`, and runs
     `claude mcp add --scope user {{CLI}} -- ~/.local/bin/{{CLI}} mcp`.
   - Codex: it adds the MCP server to `~/.codex/config.toml` and the
     instructions to `~/.codex/AGENTS.md`:

     ```toml
     [mcp_servers.{{CLI}}]
     command = "/Users/you/.local/bin/{{CLI}}"
     args = ["mcp"]
     ```
4. Start a new agent session, so it loads the MCP server.

## Use it from a terminal

```
{{CLI}} add deps --schedule "0 9 * * wed" --claude "Update outdated dependencies and open a PR" --permission-mode acceptEdits
{{CLI}} add backup --schedule "30 2 * * *" --command "rsync -a ~/notes /Volumes/backup/"
{{CLI}} add shop-web --schedule @always --command "npm run dev" --restart-on failure --max-restarts 5
{{CLI}} list
{{CLI}} run deps --wait
{{CLI}} runs deps
{{CLI}} log deps.3
```

A new job runs in the current folder; `--dir` changes it.

| Command | What it does |
|---|---|
| `{{CLI}} status` | Daemon version, jobs, runs and the next run |
| `{{CLI}} list` | The jobs |
| `{{CLI}} show ID` | One job |
| `{{CLI}} add ID --schedule S --command C` | A shell job; `--claude P` or `--codex P` for an agent job |
| `{{CLI}} add … --replace` | Change a job |
| `{{CLI}} remove ID` | Remove a job, its runs and logs |
| `{{CLI}} enable ID`, `{{CLI}} disable ID` | Turn a job on or off |
| `{{CLI}} run ID [--wait] [--early]` | Run now; `--wait` prints the output and exits with the run's code; `--early` runs the next scheduled time now, so it does not run again at that time |
| `{{CLI}} attach RUN` | Open the console of a running claude job, to watch it and type into it (needs tmux) |
| `{{CLI}} cancel RUN [--kill]` | Stop a run: SIGTERM, then SIGKILL after 10 s; `--kill` at once |
| `{{CLI}} pause`, `{{CLI}} resume` | Stop or start every schedule |
| `{{CLI}} runs [ID]` | Recent runs, newest first |
| `{{CLI}} log RUN` | The output of a run |
| `{{CLI}} metrics RUN` | What a run's processes used over time: CPU, memory, disk |
| `{{CLI}} next "S"` | The next times of a schedule |
| `{{CLI}} message "TEXT"` | From inside a run: a message to you, in the app's Chat |
| `{{CLI}} report success\|error [--note TEXT]` | From inside a run: how its work went, apart from the exit code |
| `{{CLI}} messages` | The messages from runs, newest first |
| `{{CLI}} config` | Show or change the settings: `--max-concurrent N`, `--log-budget-mb N` |
| `{{CLI}} secret set NAME` | Store a secret's value in the Keychain |
| `{{CLI}} secret describe NAME "TEXT"` | Change a secret's description |
| `{{CLI}} secret list` | The secrets, without values |
| `{{CLI}} secret remove NAME` | Remove a secret |
| `{{CLI}} guide` | The instructions for agents (the last part of this page) |
| `{{CLI}} mcp` | The MCP server, for agents |

Every command takes `--json` for the daemon's reply as JSON.

Options of `add`: `--dir DIR`, `--model M`, `--permission-mode MODE`
(Claude), `--arg A` (one more argument for claude or codex, repeat it),
`--env NAME=VALUE`, `--secret-env NAME=SECRET`, `--timeout 30m`,
`--no-catch-up`, `--disabled`, `--note TEXT`, `--icon FILE` (an SVG file up
to 64 KB, shown for the job in the menu bar app; scripts and links in it are
removed; `--icon ""` removes it), `--icon-colors` (draw the icon in its own
colors, not in the text color). For a monitor (`@always`):
`--restart-on always|failure|success`, `--max-restarts N`,
`--restart-delay 5s`, `--stop-code N` (repeat it).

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
matches, as in classic cron. Check a schedule with `{{CLI}} next "0 9 * * wed"`.

## Random times

`@random 4/day gap 3h` runs a job 4 times a day at times LocalCron chooses
(the **Random** button in the editor). It has no list of times: LocalCron
chooses the next time when a run ends, and shows it as the job's next run.

- `N/day`: the runs a day, 1 to 100.
- `gap 3h`: the least time from the end of a run to the start of the next
  one, also over midnight. Without it, two runs can be minutes apart.
- `09:00-21:00`: a run starts only in this part of the day. Without it, at
  any time of the day.
- A day has fewer runs when they do not fit any more: the job was added
  late in the day, or its runs took long.
- A time the Mac slept through runs when it wakes, as for every job.
- Run Now is outside the schedule: it is not one of the day's runs. Run the
  chosen time now with `--early`; the next time is chosen when that run ends.
- The chosen time stays when LocalCron starts again, and when the job is
  saved with the same schedule. A new schedule gets a new time.

## Monitors

A monitor keeps a program running: a dev server, a worker, a watcher. Give
it the schedule `@always` (the **Always on** button in the editor).

1. {{APP}} starts it when you save it, turn it on, or when {{APP}} starts.
2. When its run ends, {{APP}} decides by its restart settings:

| Setting | Default | What it does |
|---|---|---|
| Restart after (`--restart-on`) | every end | `failure`: only after an exit code other than 0, a signal, or a reported error. `success`: only after exit code 0 |
| At most (`--max-restarts`) | no limit | The most restarts in a row. Then the monitor stops and you get a message |
| Wait (`--restart-delay`) | 5 s | The wait before a restart. It doubles with each restart in a row, up to 5 min |
| Stop codes (`--stop-code`) | none | Exit codes that never start it again |

A run that stays up 1 minute resets the count of restarts in a row.

Example: `--restart-on failure --max-restarts 3 --restart-delay 2s`.

1. The program crashes at 10:00:00. It starts again at 10:00:02.
2. It crashes again at once. It starts again 4 s later, then 8 s later.
3. It crashes a fourth time. That is more than 3 restarts in a row, so the
   monitor stops, and the Chat page shows a message.

A monitor's run has no time limit and does not take one of the
`max_concurrent` places. Stop stops it until Run Now (or Start) starts it
again; Turn Off stops its run too. A change to what it runs starts the new
command at once; a change of only the note or the restart settings keeps
the run going. A pause keeps a monitor's run going, but no restart starts
until resume.

## Secrets

A token or key goes in a secret, never in `--env`: `env` is saved as plain
text. The value is kept in your login keychain, so runs at night can read it.

1. Store it: `{{CLI}} secret set github-token --description "Fine-grained token, repo shop, github.com/settings/tokens, expires 2027-01-31"`.
   It asks for the value with no echo. Or pipe it in:
   `pbpaste | {{CLI}} secret set github-token`, or from 1Password:
   `op read "op://Private/GitHub/token" | {{CLI}} secret set github-token`.
   The menu bar app's **Secrets** tab does the same.

   From a file of settings, with `--key`, the path of the value in the
   file. The secret keeps its own name. The file's name says its format;
   `--format env|json|ini` says it when the name does not.

   | File | `--key` | Example |
   |---|---|---|
   | `.env`, `.env.local`, `*.env`, any other name | the variable | `--key GH_TOKEN --file .env` |
   | `*.json` | a dotted path, array indexes as numbers; or a JSON Pointer `/a/b` | `--key services.github.token --file config.json` |
   | `*.ini`, `*.cfg`, `*.conf`, `credentials`, `.npmrc` | `section.key`, or a key before any section as written | `--key default.aws_secret_access_key --file ~/.aws/credentials` |

   - A 1Password Environments `.env` is a named pipe: give its path as
     `--file`. It is read once, so 1Password asks once.
   - From a pipe: `cat .env | {{CLI}} secret set github-token --key GH_TOKEN`
     (stdin is `.env` unless `--format` says otherwise).
   - An error names the keys that are there, never a value.
2. Name it in a job: `--secret-env GH_TOKEN=github-token`. The run gets the
   value as `$GH_TOKEN`.
3. Allow the job: in the icon's menu, **Waiting for your OK**, then
   **Allow Secrets for …**, with Touch ID or your password. Only the menu bar
   app can do this, and only for the job as you saw it: a change to its
   command, prompt, arguments, folder, env or secrets needs a new OK. A
   new schedule does not.

Run logs show a value as `<secret NAME>`. The description says how to make a
new value when this one expires or leaks.

## Runs

- At most 2 runs at a time by default (`{{CLI}} config --max-concurrent N`);
  others wait in a queue.
- A job never runs twice at once: a run that comes while one is queued or
  running is skipped.
- A run stops after its timeout, 1 hour by default (`--timeout`). A
  monitor's run has no timeout.
- A run ends when its first process ends. Every process it started that
  still runs then is stopped: SIGTERM, then SIGKILL after 10 s. This also
  finds a process that left the run's process group (`setsid`, a detached
  Node child), when its parent was still alive at one of the looks every
  2 s. The run log names what was stopped. To keep a server running, make
  it a monitor (`@always`), not a child of another job.
- Every 2 s {{APP}} reads what the run's processes use: CPU, memory
  (as Activity Monitor's Memory column), disk read and written, and how
  many processes there are. One look costs about 15 µs. The run log ends
  with the sums; `{{CLI}} metrics RUN` shows them over time, and the app
  draws them above the log. The CPU of a short process (a compiler that
  runs 0.5 s) is counted through its parent; its disk and memory are only
  counted when a look saw it alive.
- A job that runs once (`@at`, `@in`) is removed after its run. The run and
  its log stay in `{{CLI}} runs` until their space is needed. A Run Now does
  not remove it.
- Run logs may use 500 MB (`{{CLI}} config --log-budget-mb N`). When they use
  more, the oldest runs and their logs are deleted first. The newest run of
  each job is always kept. `{{CLI}} status` shows the space they use.
- A `claude` or `codex` run shows the tokens it used (`{{CLI}} runs`, and
  the Usage view of the app's Runs tab). They are read from the agent's own
  session file when the run ends. A `claude` run gets its own session id, so
  `claude --resume <session id>` opens it again. In the app, **Resume** on
  a finished run does this in a terminal, in the job's folder.
- A time missed while the Mac slept or was off runs once at wake, unless
  the job has `--no-catch-up`. Times missed while paused do not run.
- Runs use the PATH of your login shell, so `claude`, `codex`, `node` and
  `git` are found as in a terminal. A run also gets `LOCALCRON_JOB_ID` and
  its own id in `LOCALCRON_RUN_ID` (also as `LOCAL_CRON_RUN_ID`).

## Messages and status from a run

A job should just run. When something needs you, a run can tell you:

- **A message**: `{{CLI}} message "The backup disk is 95% full"` in a shell
  job, or the `send_message` tool in an agent job. It shows in the
  **Chat** page of the app window (click the menu bar icon), one channel
  per job, under the run that sent it. The menu bar icon gets a blue dot until you read it.
  A run sends at most 3, of at most 2000 characters each. Use it only for
  what you must know or do, never for progress. The text is Markdown:
  headings, bold and italic, lists, quotes, tables, code and links. A bare
  URL is a link, and a line break stays a line break.
- **A status**: `{{CLI}} report error --note "3 files were not copied"`, or
  the `set_run_status` tool. The exit code only says that the program ended;
  the reported status says whether the work was done. A reported error
  shows as a failed run, also when the exit code was 0.

Both work only while the run is running, and take the run from
`LOCALCRON_RUN_ID` (`--run RUN` or `run_id` to give another).
- An agent run has nobody to approve its tools: a tool that needs approval
  is refused. Give `--permission-mode` or `--arg --allowedTools …` only for
  what you accept the job may do.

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

## Watch an agent run in its console

**Install tmux** (`brew install tmux`), and every `claude` job runs in a
real Claude Code console that you can open while it works: you see what
it does, and you can type into it when something goes wrong. Without tmux a
claude job runs as before (`claude -p`): you see its output only at the end.

- Open it, while the job runs, in any of three ways:
  - the icon's menu: **Open Terminal for JOB**, or **Open Terminal** next to
    the job in the window (kitty when it is installed, else Terminal;
    Settings chooses);
  - `{{CLI}} attach JOB` in any terminal;
  - plain tmux, no {{APP}} needed: `tmux -L {{CLI}}-JOB attach`, for
    example `tmux -L {{CLI}}-weekly-review attach`. The name is the same
    for every run of the job.
- Leave it with **Ctrl-B, then D**: the run goes on. Do not use Ctrl-C or
  `/exit` unless you want to end the run.
- The run ends when Claude finishes its answer and nobody has the console
  open. When you are in it, it waits until you leave. When Claude waits
  for background work (subagents, background shells), the run waits too:
  it ends after the answer Claude gives when that work has reported back,
  or at `timeout_secs`. A background task that never ends, such as a dev
  server, keeps the run going until `timeout_secs`.
- When Claude Code does not start its work within 90 s (a dialog waits, such
  as "Do you trust the files in this folder?"), the run goes on without a
  console; its log shows the screen. Open the folder once in Claude Code
  and answer the dialog.
- The log of the run gets the console's text at the end.

## Files

```
~/Library/Application Support/{{APP}}/   jobs.json, runs.json, config.json, secrets.json (no values), daemon.sock
~/Library/Logs/{{APP}}/                  daemon.log, runs/<job>/<run>.log, runs/<job>/<run>.metrics (samples)
```

## When something is wrong

| You see | Do this |
|---|---|
| `{{CLI}}: command not found` | Menu: **Install Command Line Tool…**; open a new terminal |
| "{{APP}} is not running" | Open {{APP}}; allow it in System Settings, General, Login Items |
| A run failed: "may not read its secrets yet" | Menu: **Allow Secrets for …** |
| A run failed: "secret … is not set" | `{{CLI}} secret set NAME` |
| A secret "cannot be read" | `{{CLI}} secret set NAME` again; a rebuilt dev app cannot read values an older build stored |
| An agent run did nothing | `{{CLI}} log RUN`: a refused tool is in the output |

## Instructions for agents

{{NOTE}}
