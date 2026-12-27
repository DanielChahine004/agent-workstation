# Changelog

## Unreleased

- A question held for a tap stays answerable on the phone for up to 24 hours: each request of the hook still waits `tap_hold`, then gets `{"state":"held","ask":ID}` and posts again into the same ask (lapsed after 90 s without a request). "Show it there now" replies `{"state":"released"}`, no longer `off`. The hook must renew: deploy it together with this.
- A held question is answered on the agent's card as in "Open questions". A question the phone no longer holds lists no options, only where to answer and why (`lapsed`). A question hook that sends `"other": true` (it passes a typed answer on) also gets a text box. "Answered" stays on the card until the session moves on. The reply to the hook says `source` (`page` or `voice`) and `typed` (the questions answered in typed text: page only, at most 2000 characters, no control character).
- A waiting job shows the chain it waits on, one tappable row a job; a blocked held job has "Run the failed job again, then this" and "Run without it" (`POST /api/rerun-dep/<job>`, `/api/without-dep/<job>`); every Start, Queue and Run again says what came of it. The status lists under `refs` the runs a chain reaches that `jobs` no longer lists.
- With `[vpn] view_cmd` and `view_host`, "Show the sign-in page" shows the VPN helper's sign-in window on the phone to tap and type on, during a run, over the private network only; nothing typed or shown is written.
- A project with `plan/overview.html` has an Overview button: the page is shown sandboxed, up to 5,000,000 bytes; links, other than plain files and files holding a key are refused.
- "Voice may act", "Answer by voice" and "Answer by tap" are on unless stored off; their switch rows are gone, and the voice card names one that is off.
- "Answer by tap": a session's selector question is held for `tap_hold` (default `10m`, `JOB_TAP_HOLD`) and answered by a button on the dashboard, with no call.
- `GET /api/voice-question/next?wait=0..50&after=T` waits for the next held question.
- Stopping a job by voice is weighty.
- With `[vpn]`, you are warned (chat and push) `vpn_warn_before` (default `30m`) ahead of `limit` and at a drop, and a Waiting item stands while cluster jobs wait; `signin_url` links to the sign-in from the dashboard; `reconnect_cmd` with `reconnect_token_file` adds a Reconnect button that only your tap runs.
- A `--gpu` job under `gpu_idle_under_pct` (default 10) GPU use for `gpu_idle_after` (default `10m`) while another waits for the GPU is named in its session's job news.
- A job record holds the bytes the job read and wrote (`read_bytes`, `written_bytes`, `io_source`); `job show` prints them and `job top` has a `WRITTEN` column.
- A command card that deletes in a frozen folder is a FROZEN card: it lists the folders with their sizes and takes two taps.
- An add-on app's command inherits only the three standard descriptors, none of the server's.
- A dashboard restart drops no request: on SIGTERM `job serve` takes no new connection, lets the requests in flight finish for at most `stop_grace` (default `20s`, at most `25s`) and ends `next` waits with 204. A held question ask is answered 503 `{"state":"restarting"}` with `Retry-After`; it is not shown again until its hook posts it again. A request still open after `stop_grace` is closed without an answer (only the ask and `next` get the 503). `job use` now waits 70 s for the restart. A new install writes `KillMode=mixed` (only the server gets the stop signal) and `TimeoutStopSec=35`; an existing unit keeps its own settings. To change one, edit `~/.config/systemd/user/jobs-dashboard.service`, set both lines under `[Service]`, and run `systemctl --user daemon-reload`.
- While the VPN is down and `[vpn] signin_url` is set, the Map's VPN line shows "Sign in to the VPN", with or without the Reconnect button.
- The VPN sign-in link shows only on the dashboard's own machine (`localhost`); opened from elsewhere the page says "Sign in to the VPN at the PC". A tap on a VPN phone alert opens the Map, never the sign-in page.
- The Skills panel keeps how far each transcript was read (`skills_read.json` in the job state folder), so a restart reads only what was added. A transient read error is tried up to 3 times; a file that still fails is named and read again at the next count.
- A `job run --on` job whose ssh link drops (ssh exit 255) after its run reached the machine reads `link-lost`, not `failed`: it has not ended, `--after` jobs wait, and the job follows the run again every minute (not while the VPN is down) until it has the run's exit code, finds no run, or `link_lost_for` (`JOB_LINK_LOST_FOR`, default `12h`) has passed. The record's `link` holds the time of the drop, the attempts and what happened.
- A `link-lost` job's run that had already ended ends with the machine's exit code; an attempt to follow it that does not answer is ended; the run's ssh calls set `ServerAliveInterval` and `ServerAliveCountMax` (`ssh_alive_interval`, `ssh_alive_count`); a reused pid on the machine is not followed. A link lost during `--fetch` reads `link-lost` too, and so, for 3 minutes at most, does a start that broke off before the machine answered. `job reattach` never starts a run. An unreadable exit file fails the job as outcome lost. The log is not duplicated at a reattach.
- Waiting items name the session that filed them: `job step --wait` and `job wait-item add` record `filed_by`, the status `waiting` record has its `session` and name, and `agents[].user_waits` lists each session's open ones. Items filed before stay unnamed. An older `job` cannot read a `plan/waiting.jsonl` line with `filed_by`.
- The status `waiting` list holds everything that waits on you, each record with a `kind` (also open questions, tree steps, plans, `waiting.jsonl` items and command cards); the page counts from it, so voice and alerts see what the page sees. The phone is told once per new item ("Waiting on you: PROJECT", under "An agent needs me"), with a chat line.
- The phone is told once when a disk has less than `disk_warn` free (default `55G`, `0` off; above `disk_floor`): for the drive holding the WSL disk file, with that file's size. `job top` shows the line.
- `job run --slot NAME` (repeatable): the job waits in the queue until one of the slots of NAME (`[slots.NAME]`: `count`, optional `paths`) is free, reserving no memory, and reads `waiting: NAME slot, used by ...`. The command gets `JOB_SLOT_<NAME>` and `JOB_SLOT_<NAME>_PATH`.
- A running job whose processes used under 1 % of one core for 3 minutes reads `idle 3 min: <what it waits on>` (lock file, child wait, network, sleep, unknown).
- A job that has waited 2 minutes for memory or the GPU says why it would not move to a cluster machine. New `job run` flags `--here` and `--timing`; `--fetch` is taken without `--on`. Config `[autoon] reasons` (default `true`). Nothing is moved yet.
- A job is refused, with the disk and its free space, while a disk it would fill has less than `disk_floor` free (default `15G`, `0` off); a waiting job waits and says why. `--force-disk` lets one job through.
- `job run --score` now needs `--sealed DIR` (scores it) or `--sealed-make DIR` (generates it) and gives the command `JOB_SCORE=1`; a run that ends done records itself in `SEALED_STATUS.json` beside the folder. `job sealed status DIR` reads it; `job sealed generated DIR --job ID` records a generation after the fact.
- `--disk` and the config's `mem_cap` refuse a number with no unit under 16 MB, as `--mem` does.
- `job ls --json` and the status data say `has_ended` (true or false) for each job; `ended` is still the time it ended.
- `job run --options-json` lists every option of `job run`, with whether it takes a value and may be repeated.

## 0.1.4 (26 Dec 2026)

- `job` builds on macOS again.
- On a machine without systemd, a job paused just as it starts stays paused (its command used to run on).
- A push from a command card no longer deletes or moves a branch here with git 2.56.

- A job run as a shell line (`bash -c`, `;`, `&&`, `|`) is named after the first program it runs, past loops, conditions, groups and shell builtins (it was named `for`, `while` or `{ time`).
- The queue counts a job at what its past runs held (1.25 x the largest of the last 5), not at its `--mem`, which stays the kill limit; `job run` and `job show` say the figure and why. The memory guard records each job's held peak, and no longer takes a job that outgrew its need to need nothing more. Config key `reserve_from_history` (default `true`).
- The queue counts a job at what its past runs held (1.25 x the largest of the last 5), not at its `--mem`, which stays the kill limit; `job run` and `job show` say the figure and why. The memory guard records each job's held peak; its freeze and thaw test still counts the stated need (`--mem`), and no longer takes a job that outgrew its need to need nothing more. Config key `reserve_from_history` (default `true`).
- Every job's record holds `commit` and `dirty` (the code as the command started), and the command gets `JOB_COMMIT` and `JOB_DIRTY`. `job show` adds `commit_short`.
- A `job run --on` job shows the command you gave (the job's Details, `job show`, `job ls --json`, the log header); the generated ssh script is in a closed fold and in the log. Its name is the program, past leading pixi options, `env` and `NAME=value` words.
- "Later" on the Waiting on you list: a tree step or `job wait-item` entry can be put aside until a date or an event, and comes back by itself (a date) or when you or the session say it happened.
- A job started while an update replaces `job` still starts (it failed with `Failed to find executable .../job (deleted)`). A removed binary is named as removed.
- `job step list --ready` leaves out a step that already has a live run, or a held one that may start by itself, and names the run.
- A `job run --after` job that waits says for which job, about how many minutes that has left, and how many more.
- A job waiting for memory no longer holds every later job back: one that fits and whose `--eta` ends before the blocked job's expected start passes it, and both records say so. The blocked job's line says when it is expected to start. Config key `backfill` (default `true`).
- The memory guard never leaves every job paused: with no job working on this machine (a `--on` job does not count), or none using CPU for a minute, it resumes the paused job closest to done, else the oldest. A resumed job is not paused again for 60 s unless the hard floor is hit; the last running job is never paused, and at the floor the guard says so on the job and in its journal. A waiting job's reason lists paused jobs as `held by paused NAME`.
- The memory guard never leaves every job paused: with no job working on this machine (a `--on` job does not count), or none using CPU for a minute, it resumes the paused job closest to done, else the oldest. A resumed job is not paused again for 60 s unless the hard floor is hit; the last running job is never paused, and at the floor the guard says so on the job and in its journal. A waiting job's reason lists paused jobs as `held by paused NAME`. The only working job is not frozen; one job is frozen at most 3 times in a row (the count starts again after 10 minutes), then left running with a note; a thaw needs 1.5 GB free on the machine and 10 s since the last freeze, except when the queue is stalled; a long pause is explained on the job each minute and ends after 15 minutes if the job fits under the cap.
- Voice does what a tap does: a weighty voice act runs on your spoken yes, and voice may approve plans, mark waiting items done, turn "Answer by voice" and answer questions that name a merge or deletion (marked in the record). Sign-in and new devices stay with the tap. `voice_acts_need_tap = true` restores the old rules.
- A session asked for with `job session propose` starts by itself (`session_needs_go = true` restores the Go tap).
- Voice does what a tap does: a weighty voice act runs on your spoken yes, and voice may approve plans, mark waiting items done, turn "Answer by voice" and answer questions that name a merge or deletion (marked in the record). Sign-in, new devices and another release or fork stay with the tap; voice approves only the plan version it read back. `voice_acts_need_tap = true` restores the old rules.
- Voice does what a tap does: a weighty voice act runs on your spoken yes, and voice may approve plans, mark waiting items done, turn "Answer by voice" and answer questions that name a merge or deletion (marked in the record). Sign-in, new devices and another release or fork and the update mode stay with the tap; voice approves only the plan version it read back. `voice_acts_need_tap = true` restores the old rules.
- A session asked for with `job session propose` starts by itself, at most 4 an hour and one level deep (`session_needs_go = true` restores the Go tap).
- The Map shows the VPN on the link to the cluster: the time left under `[vpn] limit` (`VPN 9 h 02 min left`), else how long it has been up; a tap shows when it ends and began. Amber in the last 30 minutes, past the limit, or off while a cluster job waits or runs.
- A session sits on the Map under its own project: the one whose `correspondence.md` heading carries its id, else its roster row's, else the one it was started in, else the one whose files it edited. Reading another project's files no longer moves it.
- A job started from a git worktree belongs to the main checkout's project, not to "Worktrees".
- "Answer by voice" is on by default and stays as you set it (the 1-hour expiry is gone). A question is held for voice only while `voice_call_url` reports a live call.
- "Answer by voice" is on by default and stays as you set it (the 1-hour expiry is gone). A question is held for voice only while `voice_call_url` reports a call that hears questions, or within 5 minutes of a phone-connector request; a loop's stand-in gives way only to a live call.
- With the new config table `[vpn]`, `Machine → Setup → Other machines` shows how long the VPN has been up (or since when it is down), and the time left under a set limit.
- The Map and the other project names use one label per project, also when the config renames it: each job in `/api/status` carries `project_label`.
- A job's every process is ended before its GPU lock and memory count are released, also one that left the shell's process group (`timeout`, `setsid`). One that SIGKILL does not end within 5 s, or that refuses the signal (a root child), is named in the job's note and its memory stays counted; if the job had the GPU no `--gpu` job starts until it is gone. `job stop ID` on the ended job tries again, else the note gives the `sudo kill` line.
- A job that needs the whole memory cap starts when nothing runs: what waiting jobs' own processes hold no longer counts. A job waiting for memory names the running jobs.
- The Machine tab ends with a Skills panel: each skill's description and full size in tokens (characters / 4), its `Skill` calls in the last 7 days, and the agent types that preload it (`GET /api/skills`, counted in the background).
- A loop's stand-in waits for you only while "Answer by voice" is on and a call is live (new config key `voice_call_url`); the switch names the Tailscale device that set it.
- `job ls` and `job top` no longer print a "process io counters: Permission denied" line for a process that has just exited.
- A slow or failing `nvidia-smi` no longer fails the status: the last good GPU reading stands for up to 30 s (`gpu_stale_s`), then the GPU is empty and `gpu_error` says why.
- The roster counts the compactions of the heading's own live session, so a retired session of the same title no longer flags its successor.
- The decision tree has no Notes button: a "Working notes" link ends its Objective panel. The project page has no Progress or Results section.
- `job run --on` limits for shared machines, new optional keys per machine: `gpu_only`, `max_threads`, `gpu_pick` with `gpu_mem_gb` (and `job run --gpu-mem`), `local_scratch`, `min_free_gb`.
- Sealed folders: with the config key `sealed_rule` set, a job without `--score` cannot read the sealed folders of its project (systemd); without systemd such a job is refused unless `--allow-sealed-readable`. It is refused when git tracks a file in such a folder. `job run --score` is refused inside another job. Without the key nothing changes.
- One "Waiting on you" list, grouped by what you do: answer, approve a plan, review, reply or fetch, then the items of `correspondence.md`. One tap approves the plans marked `job step --in-repo` that no deny word matches; every approval needs a one-use page token; the server judges each again and refuses a changed one.
- `job wait-item add|done` puts items on that list (`plan/waiting.jsonl`); `job step --reaches-others` marks a plan that is approved on its own.
- `job run` requires `--step ID` (a step of the project's `plan/tree.jsonl`, or `none`) and `--eta`; the record keeps the step and its short label. Records made before this still load and run again. A `job run` made by a running job may leave out both and takes that job's step.
- A renamed session shows its new name: the title in its transcript wins over the desktop app's and the registry's. A session titled "Old - NAME - YYYY-MM-DD", "OLD · NAME", "NAME (old)" or "NAME (retired DATE)" is never taken for a roster row's session.
- `job run --queue`: when too little memory is free, the job waits for it instead of being refused.
- `job step list --all` surveys every project's tree; steps take `--after ID`; `job step list --ready` lists the approved plans that may start.
- A failed job's reason is the last error-like line of its log, never its own command or a progress line, else `no error line found`.
- `job run` refuses a program that is not on the job's PATH (looking through `env`, `nice`, `time`, `pixi run`; on the machine with `--on`) and names a PATH entry whose space splits `env`.
- The token ledger no longer reads `claude_bg_usage.jsonl`, which nothing writes.

## 0.1.0

First release.

- `job run`, `ls`, `wait`, `logs`, `top`, `stop`, held jobs, runs on other machines (`--on`), and the dashboard (`job serve`).
- One-line install for Linux, macOS (`install.sh`) and Windows through WSL (`install.ps1`); static Linux binaries for x86_64 and aarch64, macOS binaries for both CPUs.
- `job install` starts the dashboard, opens it in a browser and prints its address; `job uninstall` removes what it wrote.
- Commands that are not built yet are hidden from `job --help` unless `python_cli` is configured.
