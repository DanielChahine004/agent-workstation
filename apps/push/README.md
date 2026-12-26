# Push alerts (an add-on app)

Web Push notifications for the workstation, built as an app of the core (spec `plan/specs/apps_core.md`, item 5). Nothing here is core code
except the command it runs, `job _push serve` (`src/push/`).

```
core /api/status --(poll 5 s)--> job _push serve --(RFC 8291 encrypt, RFC 8292 token)--> the browser's push service --> sw.js shows it
dashboard page --inject.js (bell, panel)--> /apps/push/api/{key,subscribe,unsubscribe,prefs,snooze,test,status} --> job _push serve
```

| File | What it is |
|---|---|
| `app.toml` | `command` (always on), `api` (a port the core picks; the add-on answers only the core, by its secret), `inject`, `service_worker` |
| `inject.js` | the bell in the header and its panel: enable, disable, test, what to be told about, snooze |
| `sw.js` | shows a notification, its buttons (open session, show log, snooze 1 h), re-subscribes when the browser rotates its subscription |
| `install.sh` | copies the folder into the apps folder and makes the state; `--from` copies Python's `vapid.json` and `subs.json` (read only) |

State (`apps-data/push/` in the core's state folder, `$JOB_APP_STATE`, mode 700): `vapid.json` (key pair), `subs.json` (subscriptions), `config.json` (VAPID contact URL).
It is the add-on's own: Python's `state/webpush/` is never written. Python's service worker keeps showing pushes for phones subscribed there;
this add-on's bell subscribes a device again under `/apps/push/`.

Events (as Python's `Notifier`): an agent finishes after 30 s or more of work; an agent needs you; a job fails, stops, cannot start or a long one
(5 min or more) ends; the memory guard pauses or resumes a job; memory runs out; the PC is idle 10 min; agents edit the same project; a question
selector is open 60 s; a scheduled task fails; a session reaches 10 or 12 compactions; upstream news; pull request changes and failing CI; a disk crosses under `disk_warn` free (once per crossing, to devices that want "job"); something new waits on you (once per item, to devices that want "needs you").

Not done: `waiting` alerts (Python has them switched off), the `project` kind (no counterpart in the Rust core), the CI triage class in a
"CI failed" text, project labels from `[project_labels]` and worktree names in a job's text (the add-on is a separate process; it uses the
generic label), `plain_summary` of a finished agent's last text (the first line is used when the agent has no `summary`).

Test switch: `JOB_PUSH_ALLOW_LOCAL=1` accepts a subscription at `http://127.0.0.1` (a stand-in push endpoint). Without it only `https` hosts are accepted, as Python.
