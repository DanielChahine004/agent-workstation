# Agent workstation

Run AI agents and long jobs on your computers, and watch them from your phone.

## <img src="assets/readme/computer.svg" width="26" alt=""> 1. Your computer

Download, then double-click. Setup opens by itself.

<a href="https://github.com/DanielChahine004/agent-workstation/releases/latest/download/Install-Workstation.cmd"><img src="assets/readme/download-windows.svg" alt="Download for Windows"></a>
<a href="https://github.com/DanielChahine004/agent-workstation/releases/latest/download/Install-Workstation-Mac.zip"><img src="assets/readme/download-mac.svg" alt="Download for Mac"></a>
<a href="https://github.com/DanielChahine004/agent-workstation/releases/latest/download/agent-workstation.deb"><img src="assets/readme/download-linux.svg" alt="Download for Linux"></a>

First open: your browser may ask to keep the file. Windows says "unknown publisher": **More info**, then **Run anyway**. Mac blocks it: **System Settings → Privacy & Security → Open Anyway**. Linux: the software installer opens it; then open **Agent workstation** from your apps.

## <img src="assets/readme/machines.svg" width="26" alt=""> 2. Your other machines

Setup page, **Add a machine**: its name, user and password.

## <img src="assets/readme/phone.svg" width="26" alt=""> 3. Your phone

Setup page, **Your phone**: scan the code, then **Add to Home Screen**.

<details><summary>Install from a terminal instead</summary>

| System | Paste into a terminal |
|---|---|
| Linux, macOS | `curl -fsSL https://github.com/DanielChahine004/agent-workstation/releases/latest/download/install.sh \| sh` |
| Windows (needs WSL) | `irm https://github.com/DanielChahine004/agent-workstation/releases/latest/download/install.ps1 \| iex` |

Then: sign in to Claude Code once (open a terminal, type `claude`), and run a job with `job run --why "what it makes" --step none --eta 5m -- COMMAND`. Agents: Claude Code today; other providers, including local models, are planned.

</details>

<details><summary>What the installer does</summary>

The installer asks nothing. It downloads one binary, checks its checksum, writes `~/.config/job/config.toml` with the defaults (a busy port 8765 gives the next free one, and says so), starts the dashboard and the memory guard as background services, and installs Claude Code too with Anthropic's official installer (user level, no admin password) when it is missing; a failed Claude Code install is one printed line, and the Setup page then has an Install button. On Windows the double-click download first turns WSL on if it is missing (one administrator prompt, then a restart; Ubuntu then asks once for a user name and password), and adds a hidden program at sign-in that keeps WSL running, so the dashboard stays up (the shortcut "Agent workstation (keeps WSL running)" in the Startup folder; delete it to stop that). It then opens the dashboard on its Setup page, which lists what else the workstation can use and adds it with one click, and prints the address as the last line: <http://localhost:8765>. Opt out of Claude Code with `--no-claude` (or `JOB_NO_CLAUDE=1`); `--ask` asks for the port, threads and memory cap. The Setup page is always at `Machine → Setup`.

</details>

<details><summary>Your phone, in detail</summary>

**Add** runs `tailscale serve --bg --https=443 http://127.0.0.1:PORT`: the dashboard at `https://<computer>.<tailnet>.ts.net/`, for your own Tailscale devices only (never public). It is refused when port 443 already serves something else. On Linux, Tailscale may first need `sudo tailscale set --operator=$USER`; the Setup page then shows that message. The page keeps an offline copy on the phone: with Tailscale off it says so and has an **Open Tailscale** button.

</details>

<details><summary>Everyday use</summary>

```
job run --why "what it produces" --step ID --eta 40m --by "who" [--gpu] -- COMMAND
job ls            # jobs, live first
job wait ID       # until it ends
job wait ID ID --fail-fast   # in the background: returns at the first that fails, with its cause
job logs ID -f
job --help        # every command
curl localhost:8765/api/routes   # every route the dashboard serves, as JSON
```

`--step` is required: the id of the step in the project's research tree (`plan/tree.jsonl`, written with `job step`) that the run serves, or `none`. The tree is found from the run's folder upwards, else in the main git checkout. A `job run` made by a running job may leave out both: it takes that job's step. `--queue` waits for memory instead of being refused. `--eta` is required too.

A `--check` job that exits non-zero reads `check-no` (the check said no). It reads `badsetup` (the check could not run) when it exits with `$JOB_SETUP_BROKEN_EXIT` (78), 126 or 127. A recognised check (pytest, ...) reads the same without the flag. `failed` means a fault; under `--on`, a refusal or a lost run on the machine exits 125 and reads `failed`. None of the three counts as done for `job wait` or `--after`. With `--check --expect-fail` (the check is meant to say no) a no ends `done`, "said no, as expected", and exit 0 ends `check-no`, "passed unexpectedly". `job ls` and the dashboard write `check-no` as "check said no" and `badsetup` as "setup broken".

**Later.** A tree step or a `job wait-item` entry on that list has a "Later" link: tap a date (or pick one) or name an event, and it leaves the list and every count until then. A date brings it back by itself; for an event the project's open session is told what to look for, and it or you say when it happened (`job step set ID --aside-until DATE | --aside-when TEXT | --aside-back REASON`, the same on `job wait-item set`). What is put aside is listed at the bottom of the list. Open questions and `correspondence.md` items have no "Later" yet.

**Waiting on you.** One list on the dashboard holds what needs you: open questions, tree steps that ask, plans to approve, then reviews, replies and fetches that a session adds with `job wait-item add --kind review --title "..." --url https://...` (kept in the project's `plan/waiting.jsonl`; `job wait-item --help`). One button approves the plans a session marked `job step --in-repo` (they only read and write inside their own repo); approving takes a one-use token the dashboard page asks for. A plan without the mark, or that names a merge, deletion, force-push, message or post to someone, spending, sealed or held-out data or the objective, or is marked `--reaches-others`, is approved on its own.

A step's `--wait` and `job wait-item add` record the session that filed them (`filed_by`), so the list names it. The server keeps that list in the status key `waiting` (with the command cards, which have their own button on the page), so every reader sees the same items; each record has a `kind` (`question`, `step`, `plan`, `wait_item`, `wait_error`, `command`, `item` for `correspondence.md`, `disk`, `vpn`), and `agents[].user_waits` lists the ids each session filed. The status key `wait_pill` is always `false`: it only keeps the count of this list out of the number on the tab title and app icon (open questions still count). Each new one is pushed to the phone once, under "An agent needs me", and written in the chat; one already older than 30 minutes when first seen is not. Open questions, low disk and the VPN keep their own alerts.

**Command cards.** A delete (`rm`, `find`, `git clean`) filed with `job command propose` in a folder whose name ends in `frozen` (not `unfrozen`) is a FROZEN card: it lists each such folder with its size and file count, takes two taps (the second within 10 minutes of the first) and never runs by itself (no `--when`, not in Run all). Sealed folders stay refused.

**Pull-request review (server side; the page comes later).** A session that prepares changes and replies for someone else's repository writes them as one file, `NAME.review.json`, into the folder `review_dir` names: one item per reply or change, each naming what it would do outside your PC (`push`, `force_push`, `post_reply`, `post_comment`, `edit_description`, `open_draft_pr`). The dashboard keeps your decision on each item (approve with the text as you approved it, ask for a change with a note, or no reply), and your go, in its state folder (`reviews/`), and never posts or pushes anything itself.

- A file with an unknown field, kind or action is refused by name with the reason. A file named `NAME.example.review.json` must carry `"example": true` and the other way round, and an example can never get a go. `job review check FILE` tells a writer the same.
- The server computes each item's hash (SHA-256 of the item with sorted keys and no spaces). A decision counts only while that hash stands; a new `head` reopens every item that pushes.
- The go is taken only when every item is decided, none is sent back, the file is not an example and names its `checks`. It records the list shown (item, actions, exact text with the item's footer, hash), `base`, `head` and the branch, and is void once any of these or a decision changes. A force push needs a second, recorded tap.
- Decisions and the go come only from the dashboard page (a same-origin request with a one-use page token): no command, voice action or bare request writes one. Every session on a PC runs as you, so this stops stray files and messages, not a program that sets out to act as you.
- The acting session reads the go with `job review go NAME` (exit 1 when there is none to act on) and writes each result once, in order, with `job review outcome NAME N done LINK` or `... failed REASON`; after a failure the go is spent.
- Routes: `GET /api/reviews`, `GET /api/review/NAME`, `POST /api/review/NAME/decide`, `/go` and `/go/force`; the status key `reviews_ver` changes when their answers do.

**Overview.** A project with `plan/overview.html` has an **Overview** button on its project section and page. The page is shown sandboxed (no script, nothing from the web; inline styles and `data:` pictures only). Refused, with the cause: a link (the file or `plan/`), anything but a plain file, more than 5,000,000 bytes, or a file that holds a private or secret key.

**Use counts.** The dashboard keeps, per day, how often each route pattern and each fixed tab, sheet or dialog name was used (never a path, query, body, client or session), for the newest 60 days, in `use_counts.json` in the state folder; they stay on your machine, and `job features` lists them, the never used first.

**Field probe.** The open page times itself and posts one summary a minute of visible use, and when it is hidden: long tasks and long animation frames at rest and in use, frame gaps in a 1 s burst every 5 minutes, poll counts, bytes and durations, screen and connection figures; numbers and fixed labels only. The record stays on your machine (`perf_probe.jsonl` in the state folder, 14 days, at most 5 MB); `job perf-probe` prints it.

**Memory log.** Each admission decision (admitted, queued, refused) and each memory kill is one line of `mem_log.jsonl` in the state folder, with what was counted for every job: age, held memory, reservation and its source. `job mem-log [--days N] [--json]` prints it. The memory guard also keeps each job's held memory over time (`memseries/`, at most 360 points a job). Sizes, job IDs and times only.

A job shows live on its dashboard card by printing lines to its log: `PROGRESS 60/300 loss 0.31 acc 0.87` draws a progress bar and one curve per name-number pair (a new pass starts where the step count goes back), and `VIEW plan/preds.png` shows that picture or `.html` page, reloaded each time the job rewrites it (the file must be inside a project folder the dashboard shows).

</details>

<details><summary>Versions: pick one, stay on it, or update</summary>

`Machine → Versions` lists every release, newest first, with the one you use ringed. One tap on **Use** switches to that release (also older ones); your jobs and settings stay, and jobs that are running keep running. A switch downloads the release for your machine, checks its SHA-256, keeps it, points the installed `job` at it with one atomic rename and restarts the dashboard and the memory guard. The previous version is always kept: `job use previous` goes back.

```
job update                  # the newest release of the line you use (same as: job use latest)
job use v0.3.0              # a given release; job use latest; job use previous
job use v0.3.0-lab.1 --fork someone/lab
job version                 # the list in the terminal
```

Two modes (`update = "auto"` or `"stay"` in the config file; the page switches them): **Update by itself** (the default of a new install) takes the newest release once a day, only when nobody has looked at the dashboard for 10 minutes; the page says "Updated to vX at HH:MM". **Stay on this one** changes nothing by itself and shows an Update button when a newer release is out. A build from source (no release marker) shows its commit, cannot take a mode, and can still use a release; `job use previous` returns to the source build. The page needs the releases of GitHub (unauthenticated API, cached for an hour; when GitHub cannot be reached the page shows the cached list and "offline since HH:MM").

The state folder carries a format number (`format` in it). A version that reads a lower number refuses to start and names the version that wrote the folder; `job use` refuses such a switch before it changes anything.

</details>

<details><summary>Make your own version</summary>

1. Fork the repository on GitHub and change what you like.
2. Tag it `vX.Y.Z-name.N` (for example `v0.3.0-lab.1`: your first change on top of `v0.3.0`) with the first line of the message saying what it adds: `git tag -a v0.3.0-lab.1 -m "Adds a lab-booking app"`, then `git push origin v0.3.0-lab.1`. The release workflow builds the binaries and `install.sh` of your fork; nothing in it names the original repository.
3. Others add your fork with `job version fork add you/repo` (or the box on the Versions page). Your release then hangs below the main release it is based on: the highest main tag that your tag starts with, else the tag your notes name (`Based on v0.3.0`), else it is listed at the bottom as "base unknown".
4. A fresh install of your fork: `curl -fsSL https://github.com/you/repo/releases/latest/download/install.sh | sh`; any install takes `--version TAG` and `--repo OWNER/REPO` (`... | sh -s -- --version v0.3.0 --repo you/repo`).

Voice actions: when "Voice may act" is on, the phone connector may ask the dashboard (`POST /api/connector/run`) to press a button; a light button runs at once, a weighty one runs at once too (the voice server reads it back and waits for your spoken yes), and anything `never` in `/api/routes` is refused. Stopping a job is weighty. Approving a phone sign-in is never voice's, and a Claude sign-in, adding the phone or a machine, and using another release or fork or changing the update mode (`"tap": true` in `/api/routes`) waits 5 minutes for your tap on the Map card. If the dashboard restarts while an act runs, the act reads "refused" although it may have run: look at what it acts on (the job list, the versions page) or the Map's "Voice:" line.

Switches: "Voice may act", "Answer by voice" and "Answer by tap" are on unless stored off (`<state>/connector/act.json`, `voiceq.json`, `tapq.json`; deleting the file turns it on again). There are no switch rows; the voice card names any that is stored off.

Answer by voice and by tap: a session's selector question (`POST /api/voice-question/ask`, from a `PreToolUse` hook of `AskUserQuestion` on this PC) is held, listed in `questions.open` with `id` and `voice_until`, and answered by `POST /api/voice-question/<id>/answer`. With "Answer by tap" on it is held for `tap_hold` (`JOB_TAP_HOLD`; default `10m`; the hook's own time limits must be longer), no call needed, and its card has the options as buttons and "Show it there now". With it off, it is held up to 2 minutes, and only with "Answer by voice" on and a call that hears questions or a phone-connector request in the last 5 minutes. `GET /api/voice-question/next?wait=0..50&after=T` answers `{"open": [...]}` as soon as a held question was asked after `T` (seconds since 1970), else 204 after `wait` seconds.

A helper session a session asks for (`job session propose`) is started by the dashboard by itself. The Go card stays for one that could not start (the card says why) and for one proposed before this rule.

A session starts by itself only within bounds, else it goes to the Go card, which says which: at most `session_auto_per_hour` an hour (`JOB_SESSION_AUTO_PER_HOUR`; default 4); none proposed more than 10 minutes before the dashboard saw it (for example while it was down); none asked for by a session that itself started by itself.

Two config keys (`~/.config/job/config.toml`, read at the dashboard's start) take those taps back:
- `voice_acts_need_tap = true` (`JOB_VOICE_ACTS_NEED_TAP`; default false): restores the tap for every weighty voice act and for a question or step naming a merge, deletion, force-push or upstream post, and closes step approval, a waiting item's Done and the "Answer by voice" switch to voice. With it on, `/api/routes` still marks routes with `tap`, and records still say `by` and `via` voice.
- `session_needs_go = true` (`JOB_SESSION_NEEDS_GO`; default false): restores the Go tap before a proposed session starts. With it on, `/api/routes` still carries `tap` and records still say `by` and `via` voice.

A loop's stand-in leaves a question to you only while the switch is on and a call is live; a recent connector request does not count. Config key `voice_call_url` (`JOB_VOICE_CALL_URL`): the voice server's address that answers GET with `{"live": bool, "questions_heard": bool, "t": unix seconds}`, within 2 s. Without the key, or without such an answer, no call counts as live (logged as a fallback).

</details>

<details><summary>Add-on apps</summary>

Small apps can plug into the dashboard; `job app new NAME` creates one from a template.

</details>

<details><summary>Uninstall</summary>

```
job uninstall [--purge]     # removes what `job install` wrote; --purge also removes logs and pid files
rm ~/.local/bin/job
```

</details>

<details><summary>Build from source</summary>

```
cargo build --release --locked      # target/release/job
target/release/job install          # same as the installer, with this binary
```
Settings: `~/.config/job/config.toml` (or the file `JOB_CONFIG` names). Each key below also has an environment variable, which wins. An unknown key is an error. Lists are comma separated in the environment (folder lists: `:`).

A fallback (a substitute for a step that could not be done) is named on stderr. A command prints the first of each kind and, at its end, the number of the others; `JOB_FALLBACK_ALL=1` prints every one, as `serve`, `memguard` and `mcp` always do.

<details><summary>All keys and tables</summary>

| Key | Environment | Default | Effect |
|---|---|---|---|
| `state_dir` | `JOBS_STATE` | `$XDG_STATE_HOME/job`, else `~/.local/state/job` | Where job records and dashboard state live. |
| `host` | `JOB_HOST` | `127.0.0.1` | The dashboard's address. |
| `port` | `JOB_PORT` | `8765` | The dashboard's port. |
| `reserve_threads` | `JOB_RESERVE` | `2` | Threads left free when a job's thread count is worked out. |
| `host_reserve_threads` | `JOB_HOST_RESERVE` | `4` under WSL, else `0` | Threads no job on this machine is handed, kept for Windows (the larger of this and `reserve_threads`); a `--threads` above the rest is lowered to it, with a note. A reserve of all the threads or more leaves 1 for jobs, named as a fallback. `job install` gives `jobs.slice` a CPU quota of the same threads; `job top` names a slice whose quota differs. |
| `du_root` | `JOB_DU_ROOT` | `/` | The folder the dashboard's disk scan measures. |
| `mem_cap` | `JOBS_MEM_CAP` | 75 % of RAM | Memory all jobs together may use. |
| `disk_floor` | `JOB_DISK_FLOOR` | `15G` | No job starts below this much free disk; `0` off. |
| `disk_warn` | `JOB_DISK_WARN` | `55G` | One low-disk notice below this; `0` off. |
| `disk_warn_note` | `JOB_DISK_WARN_NOTE` | `Nothing to tap here: freeing space is done from the PC.` | The last line of the low-disk notice: who acts and what you do, such as `Owner: NAME; options come by question.` |
| `analytics_history` | `JOB_ANALYTICS_HISTORY` | `analytics/history.jsonl` of the state folder, if there | A history file another tool keeps writing. Once it is old, the Machine tab says when it was last written, under the drives. A file set here and missing is named in the dashboard's log. |
| `analytics_history_stale_after` | `JOB_ANALYTICS_HISTORY_STALE_AFTER` | `26h` | How old the last write of `analytics_history` is before the line shows. |
| `vpn_warn_before` | `JOB_VPN_WARN_BEFORE` | `30m` | Warning before the `[vpn] limit`. |
| `link_lost_for` | `JOB_LINK_LOST_FOR` | `12h` | How long a `link-lost` cluster job is retried before it fails. |
| `ssh_alive_interval` | `JOB_SSH_ALIVE_INTERVAL` | `15` | Seconds of silence before an `--on` run's ssh probes the link. |
| `ssh_alive_count` | `JOB_SSH_ALIVE_COUNT` | `8` | Unanswered probes before ssh gives the link up. |
| `gpu_idle_after` | `JOB_GPU_IDLE_AFTER` | `10m` | How long a `--gpu` job may be idle while another waits. |
| `gpu_idle_under_pct` | `JOB_GPU_IDLE_UNDER_PCT` | `10` | GPU use under this percentage counts as idle. |
| `tap_hold` | `JOB_TAP_HOLD` | `10m` | How long a question is held for a tap. |
| `stop_grace` | `JOB_STOP_GRACE` | `20s` | How long a stopping dashboard lets requests finish; at most `25s`. |
| `project_roots` | `JOB_PROJECT_ROOTS` | `~/Code` | Folders that hold your projects. |
| `opt_root` | `JOBS_OPT` | `~/opt` | A second folder of projects (tools). |
| `win_code` | `JOBS_WIN_CODE` | none | A projects folder on the Windows side. |
| `claude_homes` | `JOB_CLAUDE_HOMES` | `~/.claude` | Claude folders whose sessions are shown. |
| `desktop_sessions` | `JOB_DESKTOP_SESSIONS` | none | The Claude desktop app's session folder. |
| `roster` | `JOB_ROSTER` | `~/.claude/roster.md` | The list of who does what. |
| `away_file` | `JOB_AWAY_FILE` | `~/.claude/away-mode.md` | Away mode's file. |
| `away_log` | `JOB_AWAY_LOG` | `~/.claude/away-log.md` | Away mode's log. |
| `claude_cmd` | `JOBS_CLAUDE_WSL` | `claude` | The Claude Code program. |
| `claude_win_exe` | `JOBS_CLAUDE_EXE` | none | The Windows `claude.exe`. |
| `claude_win_cwd` | `JOB_CLAUDE_WIN_CWD` | none | The Windows folder it runs in; required with `claude_win_exe`. |
| `nudge_win_cwd` | `JOB_NUDGE_WIN_CWD` | none | The Windows folder nudges and deliveries run in. |
| `bugs_ledger_cmd` | `JOB_BUGS_LEDGER` | none | Your bug-ledger command, for Bugs & PRs. |
| `python_cli` | `JOB_PYTHON_CLI` | none | A Python CLI that runs the commands not built into `job`. |
| `testproof_cmd` | `JOB_TESTPROOF_CMD` | Cargo's test command | See `job testproof`. |
| `queue_watch_tell` | `JOB_QUEUE_WATCH_TELL` | none | The session the queue watch tells of a stalled queue or an idle machine. |
| `upstream_owner` | `JOB_UPSTREAM_OWNER` | `Upstream manager` | The session told of failing CI. |
| `github_owner` | `JOB_GITHUB_OWNER` | none | The GitHub user whose repositories are listed. |
| `upstream_wake_session` | `JOB_UPSTREAM_WAKE_SESSION` | none | The session woken for upstream news. |
| `exp_build_file` | `JOB_EXP_BUILD_FILE` | none | The file that describes your experimental build. |
| `review_dir` | `JOB_REVIEW_DIR` | none | The folder your pull-request review files (`NAME.review.json`) are written to. |
| `correspondence_check_cmd` | `CORRESPONDENCE_HOOKS_DIR` | none | The folder of the `correspondence.md` picture check. |
| `win_python` | `JOB_WIN_PYTHON` | the first found | The Windows Python for drive and VPN readings. |
| `wsl_vhdx` | `JOB_WSL_VHDX` | found by itself | The WSL disk file. |
| `backups_dir` | `JOB_BACKUPS` | `~/.local/state/job-backups` | Where state backups go. |
| `backups_keep` | `JOB_BACKUPS_KEEP` | `14` | How many backups are kept. |
| `machines_file` | `JOB_MACHINES` | `~/.config/jobs/machines.toml` | The machines of `job run --on`. |
| `update_repo` | `JOB_UPDATE_REPO` | `DanielChahine004/agent-workstation` | Whose releases are the main line. |
| `forks` | `JOB_FORKS` | none | Forks shown on the Versions page. |
| `update` | `JOB_UPDATE` | `stay` | `auto` or `stay`; a new install writes `auto`. |
| `versions_dir` | `JOB_VERSIONS_DIR` | `~/.local/share/job/versions` | Where downloaded releases are kept. |
| `apps_dir` | `JOB_APPS_DIR` | `~/.local/share/job-rs/apps` | System apps. |
| `apps_json` | `JOB_APPS_JSON` | none | Link tiles. |
| `app_previews_dir` | `JOB_APP_PREVIEWS_DIR` | `<state_dir>/app-previews` | Tile preview pictures. |
| `app_previews_cmd` | `JOB_APP_PREVIEWS_CMD` | none | The command that makes them. |
| `cluster_nodes` | `JOB_CLUSTER_NODES` | none | Machines drawn on the Map. |
| `cluster_label` | `JOB_CLUSTER_LABEL` | `CLUSTER` | The cluster view's name. |
| `coordinator_session` | `JOB_COORDINATOR_SESSION` | `Coordinator` | The session never nudged. |
| `never_on` | `JOB_NEVER_ON` | none | Machines `--on` refuses. |
| `command_never` | `JOB_COMMAND_NEVER` | none | Addresses no command card pushes to. |
| `scratch_roots` | `JOB_SCRATCH_ROOTS` | none | Sessions' scratch folders. |
| `sealed_rule` | `JOB_SEALED_RULE` | none | Which folders are sealed. |
| `voice_call_url` | `JOB_VOICE_CALL_URL` | none | Says whether a voice call is live. |
| `backfill` | `JOB_BACKFILL` | `true` | A later job may pass a waiting one. |
| `reserve_from_history` | `JOB_RESERVE_FROM_HISTORY` | `true` | A job is sized from its past runs. |
| `mem_log_days` | `JOB_MEM_LOG_DAYS` | `30` | Days the memory log (`job mem-log`) keeps. |
| `mem_log_mb` | `JOB_MEM_LOG_MB` | `5` | Most megabytes it holds. |
| `voice_acts_need_tap` | `JOB_VOICE_ACTS_NEED_TAP` | `false` | Weighty voice acts wait for your tap. |
| `session_needs_go` | `JOB_SESSION_NEEDS_GO` | `false` | A proposed session waits for Go. |
| `session_auto_per_hour` | `JOB_SESSION_AUTO_PER_HOUR` | `4` | Sessions started by themselves per hour. |

Tables: `[vpn]`, `[slots.NAME]` and `[autoon]` (all below), `[loop]` (see Loop), `[project_labels]` (project name = label shown) and `[project_aliases]` (old folder name = current name).

</details>


When the dashboard is stopped or restarted (SIGTERM), it takes no new connection and lets the requests in flight finish for at most `stop_grace` (`JOB_STOP_GRACE`; default `20s`; at most `25s`; the installed services kill at 35 s). What is done with a request still open:

| Request | What the caller gets |
|---|---|
| Held selector question (`POST /api/voice-question/ask`), at once | 503 `{"state": "restarting", "id": ...}` with `Retry-After`: safe to post again |
| `GET /api/voice-question/next`, at once | 204 |
| An ask or `next` still unanswered after `stop_grace` | 503 with `Retry-After` |
| Anything else after `stop_grace` (a message send may already have delivered) | the connection closes with no answer: the outcome is unknown |

A cut-off question is neither listed nor answerable until the same `tool_use_id` posts it again; it then has its old id and hold.

A job is refused, and a waiting one is not started, while a disk it would fill has less than `disk_floor` free (`JOB_DISK_FLOOR`; default `15G`; `0` turns it off): the disk of the job's folder, of the state folder and, under WSL, the Windows drive holding the WSL disk file. `--force-disk` lets one job through and is noted on it. A `job run --on` job is not held to it (only its log is written here); the machine's own limit is `min_free_gb`.

Under `disk_warn` free (`JOB_DISK_WARN`; default `55G`; `0` turns it off; must be above `disk_floor`) on the state folder's disk or the Windows drive holding the WSL disk file, the dashboard server raises one notice, which the push alerts send to the phone. While it stands, its figures are those of the latest reading, and its last line is `disk_warn_note`, or without one says that there is nothing to tap. It is raised again only after that disk has had more than the line plus 5 GB free, and it clears itself; nothing dismisses it.

Named slots are for what only so many jobs may use at once, such as build folders: `job run --slot build` (repeatable) waits in the queue until one is free, first come first served, reserving no memory, and reads `waiting: build slot, used by ...`. The command gets `JOB_SLOT_BUILD` (0 up) and, with `paths`, `JOB_SLOT_BUILD_PATH`. A slot is free once its job has ended or is gone.
```
[slots.build]
count = 3
# paths = ["~/b1", "~/b2", "~/b3"]   # optional: one folder per slot
```
A running job whose processes used under 1 % of one core for 3 minutes reads `idle 3 min: <what its lowest process waits on>`. Nothing is stopped by it.

A `--gpu` job that keeps the whole GPU under `gpu_idle_under_pct` busy (`JOB_GPU_IDLE_UNDER_PCT`; default `10`; 1 to 100) for `gpu_idle_after` (`JOB_GPU_IDLE_AFTER`; default `10m`) while another job waits for the GPU is named in its session's job news. Nothing is stopped.

A held `--gpu` job of this PC marked `--auto-ok` (or released by `job hold-ok`) starts without your OK, like other such jobs: with `job auto-held on`, once the PC has been idle for an hour. One with `--after` does not wait for that hour: it starts when the jobs it waits for are done, however busy the PC is, and not if one failed or was stopped (`job auto-held on` is still needed). GPU jobs run one at a time. One that started this way waits while the running CPU jobs together hold more than `[gpu]` `auto_start_max_cpu_mem` (default `12G`, a guess from one fault: a GPU run failed beside a CPU job holding about 18 GB) of measured memory, or while that memory cannot be read; `job start` or your tap is not held back. A `--gpu` run with `--on` always needs your OK.

Each job's record holds the bytes its processes read from and wrote to disk (`read_bytes`, `written_bytes`, with `io_source`): `job show ID` prints them and `job top` has a `WRITTEN` column. Where they cannot be measured (macOS, `--on`, the posix back-end), it says why.

Jobs waiting for memory start first come, first served, with one exception (`backfill`, `JOB_BACKFILL`; default `true`): while the first of them cannot start, a later job that fits now and whose `--eta` ends before the first one's expected start (reckoned from the running jobs' etas, and never moved later once reckoned) starts ahead of it. Where that start cannot be estimated (a job holding memory has no eta, is past it, is paused or cannot be read, or the expected start has passed), a later job that fits now and has an `--eta` of 10 minutes or less starts ahead of it, oldest first; 30 minutes after the first one did, nothing more passes. The first job's waiting line says how many passed it, and `job mem-log` which jobs passed. A `--gpu` job does not pass while the GPU is in use. `backfill = false` keeps strict order.

**Queue watch.** Every 5 minutes `job serve` judges the local job records and sends one message per episode, from `Job manager`, by the `job tell` path. A job that `--after`s a live one is not counted as stalled or idle. `job watch` prints the verdict now.

| Condition | Holds when | Told |
|---|---|---|
| queue stalled | 3 or more jobs wait, the oldest over 30 min, no job started for 20 min | `queue_watch_tell` |
| blocking overrun | a run here is past twice its `--eta` and 60 min past it, and a waiting job cannot start or pass because of it, or the head's start cannot be estimated | the run's session: one message, naming the worst run |
| idle machine with waiters | a wait of over 15 min while running jobs hold under a quarter of the memory cap and of the job cores (GPU waits left out) | `queue_watch_tell` |
| slot held long | a waiting job has held a `--slot` for over 15 min while others wait for it | the holder's session |

A stalled queue and an idle machine open at once send one message. An episode (overrun: one per session) ends once its condition has been false for 10 min; 60 min for a stalled queue and an idle machine. Each is a line of `queue_watch_events.jsonl` in the state folder, with who was told and why a message failed. With no `queue_watch_tell`, its two conditions are recorded only.

A job that has waited 2 minutes for memory or the GPU says why it stays on this PC and would not move to a cluster machine (`job ls`, `job show`, its card; looked at again every 5 minutes; nothing is moved yet): `[autoon]` `reasons = false` turns this off. A job moves only with `--fetch`, never with `--here`, `--check`, `--score`, `--review` or `--timing` or when it names a `sealed` folder; its commit must be in its upstream branch and its tracked files unchanged. Files that do not matter to runs are listed in `job.toml` at the root of the project's repository:
```
[autoon]
ignore_dirty = ["report/edits.json"]
```

A waiting or just-started job is counted at 1.25 x the most memory (anon + shmem) its last 5 finished runs held: at least 256 MB, never above `--mem`, which stays the kill limit (`reserve_from_history`, `JOB_RESERVE_FROM_HISTORY`; default `true`). Runs match by command and folder (a git worktree under `.worktrees/REPO/NAME` counts as `REPO`), else by project and job name. A job with no such runs is counted as before; the memory guard is what records the figure.

VPN uptime (WSL, optional): when your other machines need a VPN that runs as a Windows program, the dashboard can show how long it has been up (`Machine → Setup → Other machines`, and on the Map on the link to the cluster, where a tap shows when the session ends and began). Without this table nothing is read or shown.
```
[vpn]
process = "myvpn-tunnel"    # a Windows process that starts when the VPN connects: its start time is the connection's
# interface = "*My VPN*"    # or/and: a network interface (name or description, * and ?) connected only while the VPN is up
# limit = "12h"             # your provider's session limit, if you know it, with a unit ("11h30m"): shows the time left
# signin_url = "https://vpn.example.org"     # where to sign in again (JOB_VPN_SIGNIN_URL): linked from the VPN lines of the dashboard when open on this machine, else "at the PC"; a phone alert opens the Map
# reconnect_cmd = "~/bin/vpn-helper"         # a helper program, full path, no arguments (JOB_VPN_RECONNECT_CMD): adds a Reconnect button
# reconnect_token_file = "~/.cache/vpn-token" # required with reconnect_cmd: where each start's one-use token is written
# view_cmd = "~/bin/vpn-helper"              # with reconnect_cmd: adds "Show the sign-in page", a live view you can tap and type on
# view_host = "pc.example.ts.net:8443"       # required with view_cmd: the private (Tailscale) address the view answers on
# view_login = "you@example.org"             # required with view_cmd: your Tailscale login, compared exactly
# view_devices = ["100.64.0.7", "fd7a:115c:a1e0::7"]   # the addresses of the devices that may view (your phone); none, no view
```
The server reads Windows once a minute through the Windows Python (`win_python`, else the first found), changes nothing there, and keeps the last 50 sessions in its state folder (`vpn.json`). Set at least one of `process` and `interface`; with `interface` alone, a session already up when the server starts shows as "at least" that long. All `[vpn]` keys are unset by default.

With `limit`, you are warned (chat and push) once per connection when `vpn_warn_before` is left (a top-level key, not in `[vpn]`; `JOB_VPN_WARN_BEFORE`; default `30m`), if the start was seen. A drop is told the same way, and while the VPN is down and cluster jobs wait, "Waiting on you" has one item. The Reconnect button shows when the VPN is down or within `vpn_warn_before` of its limit. Only your tap starts it, never voice: the helper is run as `vpn start --token TOKEN`, then `vpn status`, and answers each with one JSON line. A missing helper file hides the button and is named.

With `view_cmd`, while a run is going, "Show the sign-in page" opens a page of its own (`/vpn-view`, which runs no add-on's script) that shows the helper's sign-in window as a live picture you can tap and type on. The helper is run as `vpn view --token TOKEN` (the token in `vpn-view-token`, beside `reconnect_token_file`); its stdin and stdout are stream sockets; it prints `{"frame", "w", "h"}` lines and a last `{"closed": REASON}`, and reads `{"tap"}`, `{"text"}`, `{"key"}` or `{"close": true}` lines. It answers only at `view_host`, through `tailscale serve` (not on this PC's `localhost`, not through Funnel), to the login `view_login` on a device in `view_devices` (the client address `tailscale serve` puts in `X-Forwarded-For`; list both a device's IPv4 and IPv6 address), for the one who opened it. It closes when the run ends, after 10 minutes, or 30 s after the page stops asking (leaving the page without "Close view" asks it to close at once, which the browser does not always deliver).

No view opens unless a device can be told of it: the `push` add-on of this program must be installed and running, with at least one device subscribed whose job alerts are on and not snoozed. Each opening alerts it (a push service that fails to deliver is not noticed). No view opens while another add-on has an `inject` script or service worker: only `push` and `voice` may, and only with their `app.toml`, command and scripts byte for byte as built into this program, as the files are when you ask for the view. An installed copy that differs, also one from an older version, is named "changed since install": delete its folder in the apps folder and run `job app install` again (for `push`, `apps/push/install.sh`).

What you type and see stays in memory: it is in no log, record or browser storage, and `<state>/vpn-view.log` holds only when a view opened and closed. While the server holds any of it, your other programs cannot read the server's memory (Linux), and it wipes what it frees.

#### What remains

- A program that runs as your user on this PC can open a view during a live run with a forged request over loopback TCP (the `Host`, a login header, a client-address header, the headers of a page load for the one-use value and the page header; no secret, the values are in the config file), then watch and type. You get the alert, unless that program has also silenced it (it can change your subscriptions or the running add-on). It can also run the helper itself, or replace the helper or this program.
- The check of the add-ons reads the files when the view is asked for. It does not show what is already running: a script your dashboard page loaded earlier stays in that page until you reload it, and files changed and put back are not noticed. The view's page loads no such script, but a hostile script still in the dashboard page could show a false sign-in view there. After removing an add-on you did not trust, reload the dashboard before you tap the button, and change the password if you typed it.
- Programs that may trace others (root; any of your programs where `kernel.yama.ptrace_scope` is 0; macOS tools with that right) can read the helper's memory and its sockets. A Windows helper can be read by your Windows programs. The bytes also pass through `tailscale serve`, the browser and the phone, which this program does not wipe.
- On macOS the server's memory is not closed to your other programs.
- If the server is killed, the helper gets the end of its input, then after 3 s it and what it started are killed (Linux). Not ended: a process that something outside the helper's process tree started for it; on Linux, what the helper started in a session of its own if its supervisor (`job _supervise`) is killed too; on macOS, a process that left the helper's process tree; a Windows helper started from WSL is told only by `close` and the end of its input, so it must end on those and keep its own time limit.

</details>

Every job's record holds the code it ran: `commit` (HEAD of the job's folder's repository as the command starts) and `dirty` (tracked files differ from HEAD, staged or not; untracked files do not count). The command gets `JOB_COMMIT` and `JOB_DIRTY` (`1` or `0`). Outside a git repository `commit` is null and neither variable is set. When git fails or takes over 10 s (also warned), `commit_why` says why: what it could not tell is null and its variable unset; a failure at the start keeps the values read at registration (`commit_read`). An `--on` job has its pinned commit and `dirty` false. If HEAD or `dirty` changed between registration and start, `commit_submitted` and `dirty_submitted` keep the earlier values. `job show ID` adds `commit_short`, such as `1a2b3c4 + changes`.

`job testproof COMMIT [--repo DIR] [--cmd CMD] [--json]` shows that a commit's new tests fail on the old code. In a scratch worktree it runs the test targets the commit adds or changes under `tests/`, then puts every other file back to the parent's and runs them again. The result is `Proven` (the only exit 0), `NotProven` (names the targets that also passed on the old code), `NoTests` or `CannotRun` (says why). A compile error on the old code counts as a failure; the report keeps each run's last lines. `--cmd` (or the config key `testproof_cmd`) is a shell line with `{name}` or `{file}`; in a Cargo repository the default is `cargo test --test {name}`. Tests inside `#[cfg(test)]` in source files are not covered.

`job mem ID SIZE [--force-mem] [--force] [--by NAME]` changes the memory cap of a running or paused job (systemd only). Another session's job needs `--force`, as `job stop` does. A raise must fit in the memory free now, as at a start (`--force-mem` skips that check, never the jobs cap); a cap under the memory the job holds is refused. The unit's `MemoryMax` is set and read back before the record changes, and the job's log gets one line.

<details><summary>Runs on another machine: `job run --on MACHINE`</summary>

```
job run --on node1 [--code COMMIT] [--fetch 'GLOB' --fetch-to DIR] [--share] --why "..." --step ID --eta 40m -- COMMAND
```
- The machine list is `~/.config/jobs/machines.toml` (config key `machines_file`), one table per machine:
  ```
  [node1]
  ssh = "node1"                 # ssh alias
  root = "~/work"               # working root on the machine
  env_files = ["pixi.toml", "pixi.lock"]   # what makes up the environment (see below)
  # env_build = "make -C kernels"          # optional: run once in a new environment, to build from the other env_files
  env = { PIXI_CACHE_DIR = "/tmp/pixi-cache-$USER" }   # optional; $NAME expands on the machine
  ```
- All keys of a machine's table (`ssh` and `root` are required; GB means 1024^3 bytes):

  | Key | Default | Effect |
  |---|---|---|
  | `ssh` | | The ssh alias. |
  | `root` | | Working root on the machine. |
  | `pixi` | `~/.pixi/bin/pixi` | The machine's pixi. |
  | `env_files` | `["pixi.toml", "pixi.lock"]` | The commit's paths that make up the environment: a change in any gets an environment of its own. A path other than the two default ones is something `env_build` builds from. |
  | `env_build` | none | Shell text run once in a new environment's folder, inside the environment, after pixi installed it (for example a compiled extension's build command). A commit that holds an extra `env_files` path is refused on a machine without it. |
  | `env` | none | Variables exported before the command. |
  | `gpu_only` | `false` | A job without `--gpu` is refused. |
  | `max_threads` | none | A job gets `min(machine's threads, max_threads)`; a larger `--threads` is refused. Overrides thread variables in `env`. |
  | `gpu_pick` | `false` | Before a `--gpu` job starts, takes the lowest-numbered GPU with no other user's process and enough free memory (`CUDA_VISIBLE_DEVICES`); none free fails the job, naming why. It does not wait for one. |
  | `gpu_mem_gb` | `8` | Free GPU memory `gpu_pick` needs, unless `--gpu-mem` says. |
  | `local_scratch` | `false` | `TMPDIR`, `XDG_CACHE_HOME` and `PIXI_CACHE_DIR` are `/tmp/$USER-job-<job ID>` on the machine, removed at the end; overrides them in `env`. |
  | `min_free_gb` | none | A run is refused when the disk of `root` has less free than this, or than the job's `--disk`. The check runs when the job starts, after the code copy. |
- `--code` (default: HEAD of the job's repo; must be pushed) is unpacked once into `<root>/env_<env>/code/h_<short>`; the command runs in `<root>/<project>` under `pixi run --frozen --no-install` with `JOB_CODE` set to the code folder and `JOB_ENV` to the environment folder. The code folder holds the commit's files plus the untracked files (without `results/`) of the newest earlier code folder that has its own list of its commit's files (`.job_files`); a file that folder's commit held and this one does not is removed. With no such folder the commit alone is unpacked, and the start message says why.
- Environments: `<env>` is a hash of the commit's `pixi.toml`, `pixi.lock`, the machine's other `env_files` and its `env_build`. Each environment is a folder `<root>/env_<env>` with its own copies of those files; the first run that needs it installs it there (`pixi install --frozen --all`, under `nice`, then `env_build`) and makes it read-only. No start writes to an environment another job runs from, and an existing folder of an older layout (`<root>/h_<commit>`) is only read. The start message names the folder.
  - A job's own `pixi run` uses the same environment and cannot install: the code folder holds no `pixi.toml` (pixi finds the environment folder's above it), and the job gets `PIXI_FROZEN=true` and `PIXI_NO_INSTALL=true`. A script that names a manifest uses `--manifest-path "$JOB_ENV/pixi.toml"`.
  - Refused, with the cause: a commit without `pixi.toml` or `pixi.lock`; a `pixi.lock` that installs a package from a path (an editable package would stay the first commit's code); a command whose first word is a pixi task (pixi would run it in the environment folder, not the code); an install or build that fails.
  - Refused too: an activation variable set from the manifest's folder (`$PIXI_PROJECT_ROOT`), unless the command sets it from `$JOB_CODE` itself (`-- -e NAME env 'PYTHONPATH=$JOB_CODE/code' python ...`, or in `bash -c` text); the refusal names the words.
  - An activation script outside the machine's `env_files` is copied to the environment folder when it is a file of the commit inside the project (a changed one makes a new environment). Refused: any other script, and one that reads another file (`source`, `.`) or sets a variable from the project's folder; name what it needs in `env_files`.
  - A named environment is used with `pixi run --manifest-path "$JOB_ENV/pixi.toml" -e NAME` in a script or `bash -c` text (a word of its own keeps `$JOB_ENV` as written), or with `-- -e NAME program ...`; the install is `pixi install --frozen --all`, so every named environment is there.
  - Two starts with a new environment: one installs, the other waits. An install that was killed is taken over by the next start (at once on the same machine, after 2 minutes without a sign of life from another machine on a shared disk), which installs afresh.
- Old environments stay on the machine's disk. One is unused when no run you still need has its code under it: `ls -d <root>/env_*/code/h_*`. To delete one, make its folders writable first: `find <root>/env_<env> -type d -exec chmod u+w {} +` (not `chmod -R`: pixi may link one file into several environments).
- `$JOB_CODE` and `$HOME` in the command's words expand on the machine (`-- python '$JOB_CODE/run.py'`); for any other shell feature, wrap the command in `bash -c '...'`.
- `--fetch GLOB` copies `<code>/results/GLOB` back after success; a failed copy fails the job.
- Config keys for the cluster: `cluster_nodes` (`JOB_CLUSTER_NODES`, comma-separated ssh aliases; default none, so the Map shows no cluster view), `cluster_label` (`JOB_CLUSTER_LABEL`, default `CLUSTER`) and `never_on` (`JOB_NEVER_ON`: machines `--on` refuses, whatever the machine list says). `command_never` (`JOB_COMMAND_NEVER`, a list of text; default none) names addresses a command card may never push to, for example `github.com/OWNER/`. `scratch_roots` (`JOB_SCRATCH_ROOTS`, a list of folders; default none) names the folders that hold the sessions' scratch: an `rm` card strictly below one may delete test fixtures named `.git` or `.claude`, which a card refuses everywhere else. A root counts only if it is a real folder (not a link, nor behind one) that holds neither the home folder nor a project root. Commands that wait for your hand are filed with `job command propose` (`--paste --where windows-admin|wsl-sudo` for one only you can paste, `--when no-jobs` to wait for the queue) or `job run --hold --desk --does TEXT --risk TEXT`, and show under At the desk on the Map; only your tap there runs one. `coordinator_session` (`JOB_COORDINATOR_SESSION`, default `Coordinator`) is the title of the one session the nudge never messages. `[project_aliases]` maps an old project folder name to its current name for display.
- When a job run without `--on` will wait here for memory or the GPU, `job run` names up to two idle machines of the machine list, from `<state>/cluster_nodes.json` (a sample at most 10 minutes old, written by a sampler outside this repo), and counts each time in `<state>/cluster_hint.jsonl`.
- One `--on` job at a time per machine, in queue order; `--share` runs beside the others. `--gpu` with `--on` is refused unless the machine has `gpu_only` or `gpu_pick`.
- The command runs detached on the machine (log and exit code in `<root>/<project>/.job/<job ID>/`), so a lost link does not end the run there. When ssh never connected (name not resolved, connection refused or timed out, login refused), the job fails at once. When it exits 255 while the run may be going, the job reads `link-lost`: it has not ended, `--after` jobs wait, the machine stays taken, and every minute (not while the VPN is down) it follows the run again until it has the exit code, the machine has no such run, or `link_lost_for` (`JOB_LINK_LOST_FOR`, default `12h`), counted from the last time the run was seen running, has passed. Where ssh broke off before the machine said anything, so the run may never have started, the job asks for 3 minutes (3 attempts; time with the VPN down does not count) and then fails with ssh's own error, saying that whether the run started is not known; `job again` on it warns with the check to run on the machine first. An attempt that does not reach the machine, or does not say how the run stands, within 38 s is ended; once it has seen the run going, only ssh's own probes end it. A follower asks for the log from the byte it already holds. If the link fails during `--fetch`, the job stays `link-lost` with its exit code and the fetch is retried; after `link_lost_for` it ends as the run did, with a note that the files were not fetched (`--after` jobs then run without them) and the command `job reattach ID`. The run's ssh calls set `ServerAliveInterval` and `ServerAliveCountMax` (config `ssh_alive_interval` 15, `ssh_alive_count` 8; env `JOB_SSH_ALIVE_INTERVAL`, `JOB_SSH_ALIVE_COUNT`), so a link that drops in silence ends in 255 after about 2 minutes. Limits: a cluster job registered before this version still reads `failed` on 255 (its stored command has no run markers; its `job reattach` follower trusts the exit code, and writes the whole log again at each reattach); if the job's runner is killed or this computer restarts while it is `link-lost`, it ends `lost` and the run on the machine goes on (`job reattach ID`); after a rollback an older version skips the dependants of a `link-lost` job, and its queue counts that job's machine as free. `job reattach ID` starts a job that only follows the run of an ended job (one that gave up, or whose runner died) to its end and fetches its results; where the machine has no run it starts nothing and fails saying so. `job stop` stops the run on the machine too: it ends every process that carries the run's `JOB_RUN_ID` or shares a session with one (TERM, KILL after 5 s) and checks. If any is left, or the machine cannot be asked, the job reads failed, the stop exits non-zero and the reason gives the command that ends them. Not found: a process that both cleared its environment and started a session of its own.

</details>

<details><summary>Sealed folders: held-out truth a fit cannot read</summary>

Set `sealed_rule` (`JOB_SEALED_RULE`) in the config to a JSON file that says which folder names are sealed:
```
{"folder_regex": "(?i)(?:^|[_.-])sealed$"}
```
The pattern is searched for in each folder's own name (Rust `regex` syntax); other keys are ignored. A file that is missing or does not parse stops `job run`. Without the key nothing is hidden and `job run` says so.

- `job run` searches the job's project: the outermost folder from `--cwd` upwards that holds `plan/` or `.git`, stopping below the project roots and `$HOME`, and the main checkout of a git worktree. All of it is searched except the inside of `.git`; a link whose name matches gives the folder it points at. More than 200 000 folders is an error (files do not count). `job show` lists what was found as `sealed_hidden`. A job in no project (`$HOME`, a scratch folder) has nothing searched: `job run` says so and records it as `sealed_note`.
- With systemd, the command cannot open those folders. They are searched again when it starts, after any wait (`--after`, `--queue`, the GPU, `--hold`).
- A job without `--score` is refused when git tracks a file in such a folder.
- `--score` jobs can read them. They may not be started, rerun or let start by themselves from inside a job, even with `JOB_ID` unset. The command gets `JOB_SCORE=1`.
- `--score` needs `--sealed DIR` (the run scores against DIR, which exists) or `--sealed-make DIR` (the run generates DIR), both repeatable. A DIR's name is `sealed` or ends in `_sealed`, `-sealed` or `.sealed`. A run that ends `done` records itself in `SEALED_STATUS.json` beside DIR (`generated`, or one more in `scored`: job, time, commit); a run that fails writes nothing. The folder is not opened.
- `job sealed status DIR` prints `unopened (no record)`, `generated by ..., not scored` or `scored by ...`. `job sealed generated DIR --job ID` records a generation after the fact, for a done `--score` run.
- Without systemd (macOS, plain Linux) folders cannot be hidden: a job without `--score` in a project that has them is refused, unless `--allow-sealed-readable`.

What it does not stop (it guards against a script reading the truth, not against one written to get round it):
1. A folder made or moved in after the command starts.
2. A folder outside the job's project: run `job run` with another `--cwd` and read by path.
3. A link inside the project, without a matching name, to a matching folder outside it; a copy or hard link under another name.
4. Earlier commits, other branches and stashes: `git show` reads them though `git ls-files` lists nothing.
5. A job that sets another config or rule, starts its own `systemd-run` unit, or asks the dashboard to start a held `--score` job.
6. Without systemd, unsetting `JOB_ID` gets a `--score` run.
7. An `--on` job's machine.

</details>

<details><summary>Apps: the Apps tab and add-ons</summary>

The dashboard's Apps tab is part of the core. An app is a folder; an agent or `job app new` makes it, and the dashboard shows it at once (no rebuild, no restart). Everything a custom function needs (a page, a background command, a route to its server, a script that adds to the dashboard, a service worker) is declared by the app's `app.toml`.
```
job app new NAME [--project P] [--url URL] [--note TEXT]    # make the folder: app.toml and a starter index.html
job app install FOLDER                                      # copy a ready-made app folder (such as apps/voice) into the apps folder
job app ls [--json]                                         # every app, what it declares, the error of a broken app.toml
```
- Where: project apps in `<project root>/<project>/apps/<name>/` (tile grouped under the project's name), system apps in the config key `apps_dir` (`JOB_APPS_DIR`, default `~/.local/share/job-rs/apps`; group "Workstation"). The folder name is the address: lower-case letters, digits, single hyphens.
- Link tiles (a public https address, with a preview picture, opened inside the dashboard when the site allows framing) are `apps.json` (config key `apps_json`, `JOB_APPS_JSON`; same file as the Python workstation's). Previews are made by the command in `app_previews_cmd` (`JOB_APP_PREVIEWS_CMD`), run as `CMD --apps <apps_json> --dir <app_previews_dir>`; without it tiles show icons.
- A missing or broken `app.toml` shows the tile with its error. Nothing is hidden and nothing falls back.

`app.toml` (every key optional, but the file must declare at least one of `page`, `url`, `command`, `api`, `inject`, `service_worker`; any other key is an error):
```
name = "Voice call"                  # tile name (default: the folder name)
icon = "app"                         # tile icon: doc, map, play, globe, link or app (default app)
group = "Tools"                      # tile group (default: the project name, or "Workstation")
note = "one short line"              # the tile's hover text
page = "index.html"                  # a file in the folder, served sandboxed at /apps/<name>/ and opened in the viewer
url = "https://example.org/x"        # instead of page: a link tile (https only; not both)
command = "python3 server.py"        # a background command, run in the app folder as an argument list (no shell; or ["python3", "server.py"]): a file of the folder, or python3/python/node/bash/sh/deno/bun/uv and then a file of the folder; no word starts with / or ~ or (the file word) -, has `..`, holds a space, or holds $ ` ; & | < > * ?; env PORT (only with api), JOB_APP_SECRET, JOB_APP_NAME, JOB_APP_DIR
run = "while-open"                   # required with command: "while-open" (while the app is open or called, 30 s after) or "always"
api = true                           # the core picks a free port, gives it to the command in $PORT (127.0.0.1), and forwards /apps/<name>/api/* to it; `port = N` is refused
inject = "inject.js"                 # a script the dashboard page loads after start (adds a header button, a card, ...)
service_worker = "worker.js"         # served at /apps/<name>/sw.js (register it from the inject script)
```
- Every answer under `/apps/<name>/` (page, any file, the command's proxied answers) carries `Content-Security-Policy: sandbox` (no same-origin), and the viewer frames a folder app without `allow-same-origin`: a page, an SVG it navigates to or an answer of its command cannot read the dashboard's storage or call its `/api/*`. Only the `inject` script and the service worker (`.js` files) run in the dashboard's origin. The server adds a script at the start of the page that puts the app's token on its `fetch` and XMLHttpRequest calls to `api/...`; calls without the token from another origin get 403. The `inject` script runs in the dashboard page itself, with its rights.
- The command is a systemd user unit named `jobapp-<id>-<name>` (`<id>`: a hash of this server's state folder, so a server stops only the units it started; no slice: not a job, not counted against the jobs' memory cap), or a child process when the back-end is `posix` (it ends with the server). A command that stops is started again after 30 s at the earliest; a failed start, or an exit with its last output line, shows in the app's tile (`addon.error` in `/api/apps`; an app with no page then shows as an error tile). A change to `command` or the folder in `app.toml` restarts it. The core sends each call to the command with `X-Job-App-Secret` (the command's `$JOB_APP_SECRET`, new at each start): the command refuses a call without it, so only this server reaches it. It inherits only the three standard descriptors (stdin, stdout, stderr), none of the server's.
- On macOS (no systemd, no `/proc`, no cgroups): the command runs as a child process under `job _supervise`, which watches the server's pid (`ps`) and kills the command's process group when the server is gone. Two Linux-only guarantees are missing: the command gets no parent-death signal (if the supervisor is killed with SIGKILL, the command keeps running), and there is no subreaper (a process the command orphans or moves to another group is not found and not killed).
- Other macOS limits: jobs run under the Posix back-end only (no cgroups: no `oom_score_adj` for the command, memory is the resident size, no per-process I/O); the machine panel lists every heavy process as unmanaged; a Claude Code session on this machine counts as alive while its pid runs (a reused pid is not told apart); the switch of the installed dashboard to another version (`job use`) has not been run on macOS.
- Code runs only from system apps: a project app (`<project>/apps/<name>/`, which a `git pull` can change) can only show a page, and a project `app.toml` that names `command`, `api`, `inject` or `service_worker` is an error tile ("copy it in with `job app install PATH`"). `job app install PATH` makes a snapshot copy in your apps folder and prints the command it will run; a later change in the source changes nothing until you install again. There is no `job app trust`. On the posix back-end each command runs under `job _supervise` in its own process group: stop, and a dead server, end the command and every process it started (a systemd unit ends its cgroup). The supervisor is a child subreaper: a child that left the group with `setsid`, and everything a command that exits by itself leaves behind, is ended too. A systemd unit runs the command the same way (under `job _supervise --watch SERVER_PID`), so it too ends when the server stops or dies.
- The sample is `tests/data/apps/sample/` (page, command, api, inject, service worker); `tests/apps.rs` tests each part.

### Voice call add-on (`apps/voice/`)
The header's call button (with the answering-model button), the call bar with its transcript, and the voice connector card on the Map (approve, refuse, disconnect, and a line naming a voice switch that is stored off) are an add-on, not core code: look and behaviour are Python's (its CSS, markup and call code, copied). It adds nothing to a dashboard that does not install it.
```
job app install apps/voice        # copies the folder to <apps_dir>/voice and writes .job.json {"state_dir": ...}; refused if "voice" exists
rm -r <apps_dir>/voice            # removes it: within about 20 s the open page reloads without the button and the card
```
1. Flow: the page loads `inject.js` (listed by `/api/addons`) -> it adds the button, bar and card, and every 4 s asks `/apps/voice/api/state` -> `server.py` (the app's `command`, `run = "always"`, `api = true`: a port the core picks) reads `<state>/voice.json` (the voice server's address, as Python) and `<state>/connector/*.json` -> the button shows when `voice.json` exists; the card shows a pending request or a connection.
2. A call goes straight from the page to the voice server (token, then WebSocket); `voice_audio.js` (Python's stamped copy) is served from the app folder. Approve, Refuse and Disconnect post to the core's `/api/connector/*` routes.
3. A fault shows where it belongs: a bad `voice.json` or an unreadable connector file gives an error on the button's tap or on the card; a server that does not answer gives the same on the button.
4. Not in the add-on: the voice server and the connector service are untouched. A `#connect=CODE` link works (the code is read from the address the page was opened with).
Tests: `tests/voice_app.rs` (install, the two blocks, served files) and the page smoke (`compat/page/page_smoke.py`: button, card, a call that stops at the microphone, all gone with the folder).

### Push alerts (the add-on in `apps/push/`)
Phone and browser notifications as an app: its command `job _push serve` reads `/api/status` and sends Web Push (RFC 8291, 8292); its `inject.js` puts the bell and panel in the header; its `sw.js` shows the notifications. Install: `apps/push/install.sh --sub https://DASHBOARD [--from PYTHON_STATE/webpush]` (copies the folder into the apps folder and makes its state; `--from` copies Python's keys and subscriptions, read only). Details: `apps/push/README.md`; tests: `tests/push.rs` (a stand-in push endpoint), `tests/push_events.rs` (the same pushes as Python's `Notifier`).

### Loop (`job loop`)
Chosen projects keep working while you are away; a stand-in model answers their questions by the project's `## Objective` and your concerns.
```
job loop on PROJECT... [--for 8h] [--passes 40]     # off PROJECT|--all, status, log PROJECT
```
Install the binary first, then register the hooks: an older `job` exits 2 on them, which Claude Code reads as "block".
Config: `[loop] concerns = "~/concerns.md"` (needed to answer), `models = ["fable", "opus"]`, `challenger = "opus"`. Claude Code hooks: `Stop` runs `job loop hook stop || exit 1`; `PreToolUse` with matcher `AskUserQuestion` runs `job loop hook ask || exit 1` with `timeout` 600. In the same `settings.json`, `env` needs `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP` of at least `--passes` + 5. A session may run `job loop rest --why TEXT` (nothing left) and `job loop approve STEP_ID` (the stand-in approves a planned step). Acts that are hard to undo or reach other people are never answered (a word list, and each model says so of its choice). The model calls may not read the `[loop] deny_read` globs (default: sealed, held-out, unblind, `.env*`, keys, credentials). A Claude session cannot switch on or extend the loop of its own project.

</details>

## Running the checks with pixi
On linux-64, `pixi.toml` and `pixi.lock` give the Rust toolchain (with clippy), a C compiler, Python and git:
```
pixi run --locked cargo clippy --locked --all-targets -- -D warnings
pixi run --locked cargo test --locked --no-fail-fast
```

## Licence

MIT: see `LICENSE`.
