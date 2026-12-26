# Windows helper

`workstation-helper.exe` keeps the dashboard's address answering while Linux (WSL) is stopped, with one button: Start Linux. Windows
only; Mac and Linux get nothing.

```
sign-in ─► "keeps WSL running" shortcut ─► hidden wsl.exe sleep infinity      (as before the helper; the helper never touches it)
        └► "Windows helper" shortcut   ─► workstation-helper.exe
                                               │
                every 0.5 s: is there a WSL machine process (vmmemWSL or vmmem)? a snapshot; wsl.exe is never asked
                                               │
       proven down (none, two reads in a row, helper up 60 s) ─► listen on 127.0.0.1:<dashboard port> ─► page, record, Start Linux
       anything else (a machine, a failed read)              ─► port free ─► WSL's forwarding gives it to the dashboard
```

- **Its own life.** The helper has its own Startup shortcut and is not in the path that keeps Linux running. If it is missing,
  blocked, crashes, is killed or its record is damaged, the PC works exactly as it did without it. The cost: it cannot keep Linux
  stopped across a sign-in, since the other shortcut starts it.
- **Same address, no proxy.** WSL forwards the dashboard's port to `127.0.0.1` on Windows, and `tailscale serve` forwards the phone's
  address to that port. The helper listens there only while Linux is down, so the PC and the phone see its page at the usual address.
- **The dashboard's offline copy.** A browser that has seen the dashboard answers `/` from its service worker. Every helper answer
  carries `X-Workstation-Helper: stopped`; the dashboard page's status poll sees it and moves to `/winhelp/`, which the worker leaves
  alone. Every other address gets a 503, so the offline copy never stores the helper's page.
- **Back to the dashboard.** The page polls `/winhelp/state` every 2 s; an unmarked answer under 500 is the dashboard, and the page
  reloads to `/`.
- **Is Linux running? Fail towards "up".** The helper holds the port only on proof that Linux is down: no WSL machine process
  (`vmmemWSL`, or `vmmem` on older WSL) on two reads in a row, and never in its first 60 s, so at sign-in WSL takes the port first.
  Anything else counts as up and leaves the port to the dashboard: a machine process, a read that fails. The accepted cost: if
  another distribution (or Windows Sandbox) keeps a machine running while the dashboard's distribution is stopped, there is no page.
  A process list cut short is a failed read, and a WSL 1 distribution anywhere means no page (it runs with no machine process). After a
  Start that did not bring Linux up within 60 s, the same proof again: a minute, then two reads. Every wait is on the monotonic clock,
  so changing the PC's clock moves none of them. When the port goes, every open connection is closed with it, and a Start that
  arrives while the port is not held does nothing (409). `linux_from_processes` in `src/lib.rs`, the proof in `Helper::tick`.

## Actions
One: **Start Linux**. At the tap the page asks for a one-use token (`/winhelp/token`, good for 60 s) and sends it back with the
request. Both need the `X-Requested-By: workstation-helper` header, a Host that is this PC or its Tailscale name, and
`Sec-Fetch-Site: same-origin` when the browser sends it; the request also needs an `Origin` equal to the `Host`. Other websites are kept
out this way. The helper closes the port, then starts its own hidden `wsl.exe --exec sleep infinity`. Each request is kept in
`record.tsv` with the address it came through ("from this PC" or "over the private network"), shown on the page; `/winhelp/record`
lists the record kept (the last 500 to 1000 entries; older ones are dropped, from the file too).

**The limit.** Starting Linux is the only thing a request can do, and any program on this PC can ask for it: it can read the page and
send the request as a browser does, as it could run `wsl.exe` itself. The helper cannot tell a person's tap from such a program, so the
record says "requested", not "tapped". It adds no power a program on this PC did not have, and while Linux is down no Linux program runs
to try. A device on the private network (Tailscale) can ask too, as it can open the dashboard. A program on this PC can keep the page
from answering (by holding connections or tokens, or by ending the helper); the PC then behaves as without the helper. Only honest
clients are served well: at most 16 connections are read at once (more are closed at once) and 64 tokens open (more are refused).

By itself the helper starts nothing and stops nothing: at its start it only records that it started, it never stops Linux, and it takes
no action from its command line. If Linux comes up without a request, the page names the program that started `wsl.exe` when it can
tell.

A request is read within 5 s in all, its head at most 16 KB and its body at most 4 KB.

## Files (`%LOCALAPPDATA%\agent-workstation\`)
`workstation-helper.exe`, `uninstall-helper.ps1`, and `helper\`: `record.tsv` (the record; one that cannot be read is moved aside to
`record.tsv.damaged-<time>` and a new one started; if even that fails, the helper runs with the record in memory and says so on the
page), `helper.lock` (one helper at a time).

## Install, update, uninstall
`install.ps1` (the double-click download) first writes the "keeps WSL running" shortcut exactly as before the helper. Then, apart from
it, the helper: it downloads `workstation-helper.new.exe` and its `.sha256`, checks the checksum and that the program answers
`--version`, and only then stops the running helper, waits for it to exit and puts the new one in place. It writes the helper's own
shortcut, `Agent workstation (Windows helper).lnk` in the Startup folder (`workstation-helper.exe --port 8765`), restarts the helper
with those arguments, and says whether the process it started is still running three seconds later. The helper is installed even when the install cannot
read the dashboard address (port 8765 then). If a download fails or does not run, a helper already installed is kept: it is restarted,
and its shortcut and uninstaller are written again; with none, nothing is installed and the PC works as before.

WSL 2 only: a WSL 1 distribution runs with no machine process, so the helper could not tell that it runs. The install asks the helper
(`workstation-helper.exe --wsl-check`, which reads WSL's list of distributions in the registry) and installs or starts it only when
every distribution is WSL 2 (the `Flags` bit 0x8 WSL sets for one; `Version` there is the file-system version); a helper already
there is then stopped and loses its shortcut. The running helper checks the same before each hold. It sees only the distributions of
the Windows user it runs as: another user's are not seen.

Uninstall: Settings > Apps > Installed apps > "Agent workstation (Windows helper)". It stops the helper and removes its shortcut (found in the Startup
folder when it runs), files and entry, and nothing else. The C runtime is built in (`.cargo/config.toml`), so no Visual C++ runtime is needed; no administrator
right and no code signing.

## VPN reconnect (`workstation-helper vpn ...`)
**Okta is the real gate.** Everything below only opens the VPN page and presses two buttons; the user still approves the sign-in in
Okta on the phone, and nothing here can do that for them. The helper never types into a field and never reads one's value; if the page
shows a password field it stops and says "sign in at the PC". Passwords and cookies stay in Chrome's own profile.

```
phone / dashboard tap ─► dashboard (WSL) writes vpn-token, runs  workstation-helper.exe vpn start --token HEX      (returns in about 1 s)
                                         └► detached  vpn run:  Chrome (own profile, DevTools over a pipe, no port)
                                              open ─► okta (wait for button 1) ─► tunnel (press 1) ─► start (press 2)
                                              ─► client (the VPN client's link goes to Windows) ─► check (a stub: "not checked")
```
- `vpn start --token HEX`: starts a run, or says one is going. Exit 0 started or already running; 3 token refused; 4 too soon; 5 failed.
- `vpn status`: one JSON line from `vpn-state.json`; every field always present: `state` (`idle|running|connected|failed|sign_in_needed|refused`),
  `step` (`open|okta|tunnel|start|client|check|null`), `since`, `connected_at`, `ends_at` (`connected_at` + 36000), `error`, `do`, `run`.
  Exit 0, or 1 only if the file exists and cannot be read. It touches nothing else.
- **The token.** The dashboard writes a random token to `vpn-token` just before `vpn start --token HEX`. `start` accepts it only if it equals the
  file's content and the file is under 30 s old; the file is deleted when read, so a token is good once. A wrong, missing or stale token
  gives exit 3 and state `refused`, with the reason in `error`. The token is never written to the record, the state file or stdout.
- **The gap.** At most one run at a time (the named mutex `Local\AgentWorkstationVpn`; a second start prints the state, as `running`, and
  changes nothing), and at least 10 minutes between starts (exit 4, "next start allowed in N s"; state unchanged), except that a last run
  which failed before the Okta step leaves no wait. The wait is kept across processes as the last start's wall time and process id
  (`vpn-last-start`), because a monotonic clock does not survive a process. A clock set back restarts the 10 minutes from the time seen;
  a clock set forward ends the wait early. In plain words: **any program running as the user can write the token file and start one run per
  10 min; Okta still asks.**
- **The record.** `helper\record.tsv` (the helper's record) gets one line per step and result, such as "VPN sign-in started (run 3)". The
  VPN client's link may hold a secret: it goes to Windows and is never recorded. The helper that serves the page reads the record only
  when it starts, so VPN lines appear on its page after its next restart.
- **Sign-in needed.** If the page asks for a password the run stops, state `sign_in_needed`, and Chrome is left open (Chrome ends when its
  pipe closes, so the worker stays until the user closes Chrome; a start meanwhile answers with that state).
- **Config**, `%LOCALAPPDATA%\agent-workstation\vpn.toml` (nothing of the university is in this repo; these are placeholders):
```toml
chrome = 'C:\Program Files\Google\Chrome\Application\chrome.exe'
start_url = "https://vpn.example.invalid/portal"
button1 = "Name of the first button"      # the visible text, matched exactly
button2 = "Name of the second button"
# optional:
handoff_scheme = "f5-vpn"                  # the scheme of the VPN client's link (default f5-vpn)
headless = false                           # default false: Chrome is visible at the PC
```
- Files, in `%LOCALAPPDATA%\agent-workstation\`: `vpn.toml`, `vpn-token`, `vpn-state.json`, `vpn-last-start`, `vpn-profile\` (Chrome's profile for
  this alone, never the normal one). Tests name another folder with `WORKSTATION_HELPER_VPN_DIR` and another lock with
  `WORKSTATION_HELPER_VPN_MUTEX`, and touch nothing real.
- Test: `cargo test` covers every rule with fakes. `cargo test --test vpn_chrome -- --ignored` (Windows, needs Chrome; set
  `WORKSTATION_HELPER_TEST_CHROME` for another path) drives real Chrome against local stand-in pages (`tests/vpn_pages/`) with a stand-in link
  scheme, `f5-vpn-test`, registered under HKCU for the test and removed after.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`; `tests/install_ps1.rs` runs install.ps1's
helper part on Windows in a scratch folder); `cargo build --release` on Windows. `cargo run --example page > page.html` prints the page
with a sample record. The version must be the `job` crate's (`tests/version.rs`); a release runs the tests before it builds the helper.
