# State-file schema of the Python workstation (frozen reference)

What `job.py` and `connector.py` read or write under `STATE` (`$JOBS_STATE`, default `<install>/state`). Derived from the code (writer and reader named per kind). The live state was used only to confirm that file names exist and to check field types with `check_state.py`; no values were copied.

Files: `schemas/<kind>.schema.json` (JSON Schema 2020-12), `kinds.json` (index: pattern, format, writer, reader, status), `check_state.py` (validator, stdlib only), `build_schemas.py` (generates all of these, including this file).

## Conventions
1. **Atomic writes.** A record is written to a temp file (`<name>.<pid>[.<thread>].tmp`, or `.<name>.tmp`), then `os.replace`d. A rebuild writes the same way, so a reader never sees half a file.
2. **Locks are `flock` on empty files**: `db.lock` (job records), `gpu.lock` (the GPU), `*.lock` beside a file (its read-modify-write). A rebuild uses `flock` on the same files so Python and Rust can run side by side.
3. **Tolerant readers.** Each reader treats a missing or unparsable file as empty (job records: counted in `BAD_RECORDS`). Unknown keys are kept: schemas leave `additionalProperties` open except for maps, which have a value schema.
4. **Timestamps** are unix seconds (float). Integer seconds: `github.json`, `upstream_watch.json`. Nanoseconds: file mtimes in `token_ledger.json`.
5. **Job ids** are `MMDD-HHMMSS-xxxx` (local time, 4 hex digits). `jobs/<id>.json`, `logs/<id>.log`, `env/<id>.json`, `progress/<id>.json` share the id.
6. **Job states**: live `held starting waiting queued running paused`; ended `done failed stopped lost skipped cancelled`.
7. **Modes.** Secret-bearing files are mode 0600 (`env/*`, `connector/*`, `webpush/vapid.json`, `approvals/*`); `connector/` is 0700.
8. **Status column.** `live`: read or written by the two files. `legacy`: present in the live state, no code touches it; tolerate and ignore. `outside-scope`: written by `tools/` scripts; listed so the validator matches them. `scratch`: backups, temporaries, per-run folders.

## Not under `STATE`, so not here
Each project's `correspondence.md` and `plan/`; `apps.json`; approval packets and their `.request.json`/`.decisions.json`/`.posted.json` side files (`state/approvals/<id>.json` is the dashboard's own copy of `<id>.decisions.json`); Claude Code transcripts; `away-mode.md`; `calendar.json`.

## Kinds
| kind | path under STATE | format | status | writer | reader | schema |
|---|---|---|---|---|---|---|
| job-record | `jobs/<id>.json` | json | live | job.py _write (via update/cmd_run/launch/_exec); atomic replace of <id>.json.<pid>.tmp, under DB_LOCK | job.py all_jobs/load, Sampler, dashboard, `job ls\|wait\|logs\|stop...` | `schemas/job-record.schema.json` |
| job-env | `env/<id>.json` | json | live | job.py write_env at submit (scrub_env for held jobs); deleted after the run starts | job.py _exec (applies it to the command's environment) | `schemas/job-env.schema.json` |
| job-log | `logs/<id>.log` | text | live | the job's command (stdout+stderr, appended by the unit) | job.py logs/PROGRESS parser, dashboard | none |
| job-progress | `progress/<id>.json` | json | live | job.py Sampler._steps | job.py Sampler (rate/ETA) | `schemas/job-progress.schema.json` |
| db-lock | `db.lock` | lock | live | job.py _Lock (open 'w', flock LOCK_EX) | same | none |
| gpu-lock | `gpu.lock` | lock | live | job.py _exec (open 'w', flock; held for the GPU job's life) | same | none |
| pyhook | `pyhook/sitecustomize.py` | text | live | job _exec (Rust runner: embedded copy, written when missing or different; Python's copy lives beside job.py) | every Python started inside a job (its folder is first on PYTHONPATH) | none |
| agents-gone | `agents_gone.json` | json | live | job.py Agents._save_gone (tmp + replace) | job.py Agents.load_gone | `schemas/agents-gone.schema.json` |
| agents-replaced | `agents_replaced.json` | json | live | job.py Agents._save_repl (merge under agents_replaced.lock, atomic) | job.py Agents._read_repl | `schemas/agents-replaced.schema.json` |
| agents-replaced-lock | `agents_replaced.lock` | lock | live | job.py Agents._save_repl (open 'a', flock) | same | none |
| job-owners | `job-owners.json` | json | live | job.py Agents (by_path) | job.py Agents.load_owners | `schemas/job-owners.schema.json` |
| auto-held | `auto_held.json` | json | live | job.py auto-held switch (job auto-held on\|off) | job.py idle runner | `schemas/auto-held.schema.json` |
| timers | `timers.json` | json | live | Rust job serve timers (web/timers.rs; seeded by hand from systemctl list-timers at the switch) | Rust job serve timers | `schemas/timers.schema.json` |
| nudge | `nudge.json` | json | live | job.py nudge (_nudge_atomic) | job.py dashboard | `schemas/nudge.schema.json` |
| nudge-park | `nudge-park.json` | json | live | job.py _park_write | job.py _park_read | `schemas/nudge-park.schema.json` |
| nudge-send-lock | `nudge-send.lock` | lock | live | job.py nudge_send (open 'w', flock) | same | none |
| delivery-runs | `delivery_runs.json` | json | live | job.py (voice/headless delivery runs) | job.py | `schemas/delivery-runs.schema.json` |
| waiting-done | `waiting_done.json` | json | live | job.py (Done tap) | job.py waiting_done_key, DocTrack | `schemas/waiting-done.schema.json` |
| doc-track | `doc_track.json` | json | live | job.py DocTrack (atomic) | job.py DocTrack.__init__ (entries without dict secs and seen are dropped) | `schemas/doc-track.schema.json` |
| chat | `chat.jsonl` | jsonl | live | job.py Chat (append; rewritten when over CHAT_KEEP: 7 days / 500) | job.py Chat | `schemas/chat.schema.json` |
| chat-facts | `chat_facts.json` | json | live | job.py Chat.fpath | job.py Chat | `schemas/chat-facts.schema.json` |
| analytics-history | `analytics/history.jsonl` | jsonl | live | tools/analytics.py (daily; not job.py) | job.py ANALYTICS_FILE readers | `schemas/analytics-history.schema.json` |
| analytics-handoff-scores | `analytics/handoff_scores.tsv` | tsv | outside-scope | tools (not job.py/connector.py) | tools | none |
| usage | `usage.json` | json | live | job.py Usage (every SAVE_EVERY=60 s; buckets older than 40 days dropped) | job.py Usage | `schemas/usage.schema.json` |
| token-ledger | `token_ledger.json` | json | live | job.py TokenLedger (at most every TOKEN_SAVE_S=300 s) | job.py TokenLedger | `schemas/token-ledger.schema.json` |
| tokenlog | `tokenlog/calls-<YYYYMMDD>-W<nn>.sqlite` | sqlite | live | tools/tokenlog.py (standing log; not job.py) | job.py _tokenlog() (read-only) | none |
| tokenlog-state | `tokenlog/state.json` | json | outside-scope | tools/tokenlog.py (standing log; not job.py) | tools/tokenlog.py | `schemas/tokenlog-state.schema.json` |
| refusals | `refusals.jsonl` | jsonl | outside-scope | live job.py after Python main 5223754 (uncommitted work in ~/opt/jobs when 6b was done): one line per refused `job run` | that code | none |
| mem-log | `mem_log.jsonl` | jsonl | outside-scope | src/run/memlog.rs (Rust only): one line per admission decision and per memory kill | `job mem-log` | none |
| mem-log-lock | `mem_log.lock` | lock | outside-scope | src/run/memlog.rs (flock) | same | none |
| mem-series | `memseries/<id>.jsonl` | jsonl | outside-scope | src/run/memlog.rs, from the memory guard's reading | a replay of admission rules | none |
| cluster-live | `cluster_live.json` | json | outside-scope | tools/cluster_status.py (the cluster status page) | that page | none |
| doc-views | `doc_views/*` | binary | outside-scope | tools/cluster_status.py via job.note_doc_view (pictures and pages the page shows) | that page | none |
| reviewer-seen | `.reviewer_seen` | text | outside-scope | a review tool outside job.py/connector.py (one job id per line) | that tool | none |
| plan-usage | `plan_usage.json` | json | live | job.py plan-usage reader (/usage) | job.py plan_windows/plan_pace | `schemas/plan-usage.schema.json` |
| plan-usage-history | `plan_usage_history.json` | json | live | job.py (PLAN_HIST_S = 8 days) | job.py plan_pace | `schemas/plan-usage-history.schema.json` |
| du | `du.json` | json | live | job.py _du_scan (tmp + replace) | job.py du_info | `schemas/du.schema.json` |
| windu | `windu-<drive letter>.json` | json | live | job.py (Windows folder scan via python.exe) | job.py windu_load/windu_status | `schemas/windu.schema.json` |
| github | `github.json` | json | live | job.py GitHub poller (GH_POLL_S=180) | job.py /api/github | `schemas/github.schema.json` |
| pr-views | `pr_views.json` | json | live | job.py PR views cache (views_path) | job.py | `schemas/pr-views.schema.json` |
| pr-seen | `pr_seen.json` | json | live | job.py (Seen tap) | job.py | `schemas/pr-seen.schema.json` |
| upstream-watch | `upstream_watch.json` | json | live | job.py upstream_update (flock on upstream_watch.json.lock, atomic, only when changed) | job.py upstream_read | `schemas/upstream-watch.schema.json` |
| upstream-watch-lock | `upstream_watch.json.lock` | lock | live | job.py upstream_update (open 'w', flock) | same | none |
| upstream-wake | `upstream_wake.json` | json | live | by hand / dashboard | job.py upstream_wake_config | `schemas/upstream-wake.schema.json` |
| session-go | `session_go.json` | json | live | job.py sg_propose / sg_go / sg_dismiss / sg_watch (_atomic_json under session_go.lock) | job.py sg_records, GET /api/session-go | `schemas/session-go.schema.json` |
| session-go-lock | `session_go.lock` | lock | live | job.py _sg_lock (open 'w', flock) | same | none |
| ci-triage | `ci_triage.json` | json | live | ci_triage.py CiTriage._update (flock on ci_triage.json.lock, atomic) | ci_triage.py CiTriage.records | `schemas/ci-triage.schema.json` |
| ci-triage-lock | `ci_triage.json.lock` | lock | live | ci_triage.py CiTriage._update (open 'w', flock) | same | none |
| approval-record | `approvals/<id>.json` | json | live | job.py approval decisions (dashboard record; same bytes as the <id>.decisions.json beside the packet) | job.py approvals receipt/decisions | `schemas/approval-record.schema.json` |
| approval-work | `approvals/<id>.work.json` | json | live | job.py approval_work_update (flock on approvals/.<id>.work.lock, atomic, mode 600) | job.py approval_work_read | `schemas/approval-work.schema.json` |
| approval-work-lock | `approvals/.<id>.work.lock` | lock | live | job.py approval_work_update (open 'w', flock) | same | none |
| project-results | `projects/<name>.json` | json | live | job.py Projects._save (atomic; name sanitised to [A-Za-z0-9._-]) | job.py Projects | `schemas/project-results.schema.json` |
| webpush-subs | `webpush/subs.json` | json | live | job.py PushStore (atomic) | job.py PushStore | `schemas/webpush-subs.schema.json` |
| webpush-vapid | `webpush/vapid.json` | json | live | job.py (first start) | job.py | `schemas/webpush-vapid.schema.json` |
| webpush-icons | `webpush/*.png` | binary | live | by hand / install | job.py serves them | none |
| app-preview | `app-previews/<slug>.jpg` | binary | live | tools (apps preview scaler) | job.py /api/app-preview/<slug> | none |
| voice | `voice.json` | json | live | by hand at go-live | job.py voice status | `schemas/voice.schema.json` |
| watchdog | `watchdog.json` | json | live | job.py watchdog_run | job.py watchdog_run | `schemas/watchdog.schema.json` |
| watchdog-log | `watchdog.log` | text | live | job.py watchdog_run (append) | humans | none |
| connector-clients | `connector/clients.json` | json | live | connector.py Store.write (atomic, 0600, under connector/.lock) | connector.py | `schemas/connector-clients.schema.json` |
| connector-pending | `connector/pending.json` | json | live | connector.py authorize / job.py dash_* | connector.py wait, dash_check | `schemas/connector-pending.schema.json` |
| connector-decision | `connector/decision.json` | json | live | connector.py dash_decide | connector.py wait | `schemas/connector-decision.schema.json` |
| connector-codes | `connector/codes.json` | json | live | connector.py wait / token | connector.py token | `schemas/connector-codes.schema.json` |
| connector-tokens | `connector/tokens.json` | json | live | connector.py issue (atomic) | connector.py auth check | `schemas/connector-tokens.schema.json` |
| connector-act | `connector/act.json` | json | live | job.py (Voice may act switch) | connector.py | `schemas/connector-act.schema.json` |
| connector-deliver | `connector/deliver.json` | json | live | job.py at start (secret) | connector.py deliver_via_dashboard/reply_via_dashboard/file_via_dashboard | `schemas/connector-deliver.schema.json` |
| connector-public | `connector/public.json` | json | live | connector.py at start | job.py dash_status | `schemas/connector-public.schema.json` |
| connector-deliveries | `connector/deliveries.json` | json | live | connector.py (DELIVERIES_KEEP: 24 h, 50) | connector.py reply tool | `schemas/connector-deliveries.schema.json` |
| connector-lastfile | `connector/lastfile.json` | json | live | connector.py (file fetch) | job.py Map card | `schemas/connector-lastfile.schema.json` |
| connector-log | `connector/log.jsonl` | jsonl | live | connector.py Connector.log (append, 0600; rotated to log.jsonl.1 above LOG_MAX=5 MiB) | job.py Map card | `schemas/connector-log.schema.json` |
| connector-lock | `connector/.lock` | lock | live | connector.py Store.lock (flock; shared with the dashboard) | same | none |
| voice-guard-expected | `voice_guard/<delivery>/expected.json` | json | live | job.py voice_guard_dir (O_EXCL, mode 0600, before the run starts) | voice_guard.py decide (PreToolUse hook) | `schemas/voice-guard-expected.schema.json` |
| voice-guard-allowed | `voice_guard/<delivery>/allowed` | text | live | voice_guard.py decide (O_EXCL create, mode 0600, on the first allowed SendMessage) | job.py voice_guard_check (existence only) | none |
| voice-guard-denied | `voice_guard/<delivery>/denied.jsonl` | jsonl | live | voice_guard.py main (append, mode 0600, one line per denied call) | job.py voice_guard_check (a bad line reads as {}) | `schemas/voice-guard-denied.schema.json` |
| legacy-bookings | `bookings.json \| bookings-applied.json \| bookings.lock` | json | legacy | none in current code | none | none |
| legacy-goals | `goals.json \| goals.json.before-tasks \| plans.json.before-correspondence \| questions.json.*` | json | legacy | none in current code | none | none |
| scratch | `*.bak-* \| *.tmp \| webpush/old/* \| upwatch_commit_msg.txt \| connector.env ` | text | scratch | backups by hand; *.tmp = atomic-write temps | none | none |

## What each kind holds

- **job-record**: One record per job; the single source of the job table.
- **job-env**: Environment passed to a job's command.
- **job-log**: Raw output. Lines `PROGRESS i/N label` are parsed for the progress bar; `VALUE x` lines for project metrics.
- **job-progress**: Progress step history of one job.
- **db-lock**: Empty; the flock serialises read-modify-write of job records.
- **gpu-lock**: Empty; one holder = the single GPU is taken.
- **pyhook**: Gives each multiprocessing worker JOB_POOL_THREADS threads instead of the job's thread count. Only the Rust workstation writes it under STATE.
- **agents-gone**: Sessions whose process ended.
- **agents-replaced**: Replaced session ids.
- **agents-replaced-lock**: Empty lock file.
- **job-owners**: Which session submitted which job, per --by label.
- **auto-held**: Switch for starting held jobs by themselves.
- **timers**: When each in-server timer (nightly backup, later the upstream poll and the away nudge) last ran.
- **nudge**: The last Nudge request.
- **nudge-park**: Sessions parked after a nudge changed nothing.
- **nudge-send-lock**: Empty lock file.
- **delivery-runs**: Delivery run ids.
- **waiting-done**: Done taps.
- **doc-track**: Per-project change tracking of correspondence.md sections.
- **chat**: Per-project change messages (/api/chat).
- **chat-facts**: Last-seen facts for Chat.step.
- **analytics-history**: Daily measure history.
- **analytics-handoff-scores**: Tab-separated, header `date project right part total`.
- **usage**: Machine use per hour per owner.
- **token-ledger**: Token-use ledger over transcripts (8 days).
- **tokenlog**: One SQLite file per week. Table `calls`: msg_id TEXT PRIMARY KEY, t REAL, ts TEXT, sid TEXT, model TEXT, proc TEXT, task TEXT, how TEXT, proj TEXT, sub INTEGER, agent_type TEXT, turn TEXT, trig TEXT, inp INTEGER, out INTEGER, cw INTEGER, cr INTEGER, w REAL, ctx INTEGER, src TEXT; indexes calls_t(t), calls_src(src).
- **tokenlog-state**: Read positions and titles of the standing token log.
- **refusals**: Refused runs {t, how, project, id, why}.
- **mem-log**: Sizes, job ids and times {kind, t, id, ...}; 30 days, 5 MB.
- **mem-log-lock**: Empty lock file.
- **mem-series**: Held memory of one job over time: {gap_s}, then one [t, bytes] a line.
- **cluster-live**: Live samples for the cluster status page.
- **doc-views**: Rendered views of project documents.
- **reviewer-seen**: Job ids already shown to a reviewer.
- **plan-usage**: Latest plan reading.
- **plan-usage-history**: Plan readings.
- **du**: WSL folder-size scan.
- **windu**: Windows drive size scan.
- **github**: Pull requests and CI.
- **pr-views**: Cached pull-request pictures.
- **pr-seen**: PR Seen taps.
- **upstream-watch**: Upstream watcher state. Never committed.
- **upstream-watch-lock**: Empty lock file.
- **upstream-wake**: Switch: may a poll with news wake a session.
- **session-go**: The Go card: sessions an agent prepared, started by the user's tap.
- **session-go-lock**: Empty lock file.
- **ci-triage**: Failed CI jobs of upstream pull requests, classed, and whether each was sent.
- **ci-triage-lock**: Empty lock file.
- **approval-record**: The user's decisions on a packet's rows.
- **approval-work**: Draft versions and notes per row.
- **approval-work-lock**: Empty lock file.
- **project-results**: Project metric results.
- **webpush-subs**: Phone push subscriptions (private).
- **webpush-vapid**: Web Push VAPID key pair (secret).
- **webpush-icons**: Icon files: badge.png, icon-192.png, icon-512.png, icon-maskable-512.png.
- **app-preview**: JPEG preview per app in apps.json.
- **voice**: Voice server address.
- **watchdog**: Problems already pushed.
- **watchdog-log**: Lines: `YYYY-MM-DD HH:MM PROBLEM <key>: <message> (pushed to N devices)` or `... OK again <key>`.
- **connector-clients**: OAuth clients registered by dynamic registration.
- **connector-pending**: The one sign-in waiting for approval; absent when none.
- **connector-decision**: The dashboard's Approve for a pending request (Refuse deletes pending instead).
- **connector-codes**: Authorization codes (hashed).
- **connector-tokens**: The current token pair (hashes only); at most one.
- **connector-act**: Switch: may voice send messages. Absent = on.
- **connector-deliver**: Shared secret for connector -> dashboard calls.
- **connector-public**: Public base of the connector.
- **connector-deliveries**: Messages delivered through message_session.
- **connector-lastfile**: Last file a voice chat fetched. Absent until one is fetched.
- **connector-log**: One line per connector request. Rotated copy log.jsonl.1 has the same shape.
- **connector-lock**: Empty lock file (mode 0600).
- **voice-guard-expected**: The one SendMessage call a voice delivery run may make. Exactly these two keys.
- **voice-guard-allowed**: Empty marker: the approved send was allowed. Absent = no approved send. Content is never read.
- **voice-guard-denied**: One line per denied tool call. Absent = no denial.
- **legacy-bookings**: Old memory-booking files; present in the live state, never read or written by job.py/connector.py. A rebuild must tolerate and ignore them.
- **legacy-goals**: Old goals/plans/questions stores and their backups. Ignore.
- **scratch**: Not state: backups, atomic-write temporaries and per-run scratch. A rebuild must not require them and must tolerate their presence (the validator skips them).
