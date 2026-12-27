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
**Okta is the real gate.** The helper opens the VPN page in a Chrome of its own and presses two buttons, as a person would; the user still
approves the sign-in in Okta on the phone, and nothing here can do that for them. Chrome then starts the VPN client itself, as it does when
the user clicks. The helper never types by itself and never reads a field's value; a password is typed by the user, through the live view.

```
phone / dashboard tap ─► dashboard (WSL) writes vpn-token, runs  workstation-helper.exe vpn start --token HEX      (returns in about 1 s)
                                         └► detached  vpn run:  Chrome (--headless=new, own profile, DevTools over a pipe, no port)
                                              open ─► portal (wait for button 1) ─► tunnel (press 1) ─► start (press 2)
                                              ─► client (watch up to 300 s for the client's process; then close Chrome and scrub the profile)
phone / dashboard "live view" ─► vpn view --token HEX  (pictures out, taps, text and keys in, while a run waits)
```
- `vpn start --token HEX`: starts a run, or says one is going. Exit 0 started or already running; 3 token refused; 4 too soon; 5 failed. One use,
  30 s old at most; one run at a time; 10 minutes between starts once the portal was shown; each start adds a line to the record and counts
  the phone alert it causes (`vpn-phone-alerts`: "VPN sign-in started (run N; phone alert count M)").
- `vpn status`: one JSON line: `state`, `step`, `since`, `live`, `error`, `do`, `warning`, `run`. States: `idle`, `running`, `password_needed`,
  `waiting_for_approval` (button 2 was pressed), `connected_client_started` (the client's process started after button 2), `chrome_asked`
  (a final state: Chrome was asked for the client, no client appeared in 5 s, and headless Chrome's own box cannot be pressed by anyone, so
  the run ended and Chrome was closed; the error says which origin asked and that nothing was opened), `failed`, `refused`. `live` is true
  while a worker is going (a waiting state) and false for a final one; a waiting state whose worker is gone is shown as `failed`. `vpn run`
  acts only when the last-start file names its own process as the worker `vpn start` spawned; a `vpn run` typed by hand exits 3.
- **Chrome dies with the worker.** Chrome starts suspended, is put in a job object (kill on close) and then resumed, so it and everything it
  starts end when the worker ends, however it ends (a failure, a panic or a kill ends the client too, which is right before a connection).
  The marker (`vpn-chrome-marker`) holds Chrome's id and creation time, written while it is still suspended; a later start that finds that
  very process (same creation time) alive, which can only be a Chrome left suspended when its worker died, ends it. A process with the same
  id and another creation time, or one that cannot be asked, is not ours. At `connected_client_started` the worker closes Chrome, ends
  everything still in the job except the client (matched by program name and a start after the run began), and lifts the job's kill before it
  exits, so the client outlives the worker. Every file the scrub or the launch writes in the profile is made exclusively at a random name
  (never through a link), checked on its handle (not a reparse point, one name), written through it, then renamed.
- **How Chrome launches the client.** Before each launch the profile is scrubbed and its Preferences get exactly one allow pair,
  `protocol_handler.allowed_origin_protocol_pairs = {"<portal_origin>": {"<scheme>": true}}`; every other pair is removed. A link for that
  scheme from the portal's origin then opens the client with no box; from any other origin Chrome asks (`chrome_asked`). The run presses a
  button only while the top document is on the portal's origin, and stops at a password field it cannot answer (`password_needed`).
  Chrome's `--headless=new` launches the handler for an allowed pair (measured on Chrome 159 with a stand-in scheme: both on a page load and
  on a script click; without the pair, nothing launched).
- **The live view**, `vpn view --token HEX` (its own one-use token file `vpn-view-token`; exit 3 without it). Accepted only while a run is
  going (`running`, `password_needed`, `waiting_for_approval`). It talks to the worker over a local named pipe, whose name is 128 random bits
  made for each run and kept only in `vpn-view-pipe` (the user's own folder), with an access list for the current user only (one instance,
  local clients only). The viewer opens it so that the server may learn who it is and nothing more, and before it sends anything checks that
  the process at the other end is the run's worker (the id in `vpn-last-start`) and runs as the same user; the worker accepts a connection
  only if its first line presents the token; Chrome gets no second DevTools connection or port. stdout: `{"frame":"<base64 jpeg>","w":N,"h":N}` lines (JPEG, quality 60, up to
  4 a second, 780 px wide at most), then one last line `{"closed": "<reason>"}` (written by the viewer process if the worker could not). stdin, one JSON line each: `{"tap":[x,y]}` (in the picture's
  own pixels), `{"text":"..."}` (up to 256 characters), `{"key":"Enter"|"Tab"|"Backspace"}`, `{"close":true}`; anything else is refused and
  ends the view (a line over 4096 bytes or not UTF-8 too). Before each picture and each input the worker checks that the top document is on
  the portal's origin or a configured sign-in origin; otherwise it is dropped and the view ends. An input is also dropped if the main
  document changed between the check and the input, or the element that would get it is a frame of another origin (a tap on one, text or
  keys while it has the focus). The view ends with `signed_in` (the portal's origin shows with no password field after a text was typed
  into a password field, after the run left `password_needed`, or at `waiting_for_approval`), `left_site`, `timeout` (600 s, kept by the
  worker; the viewer's own limit is 610 s), `run_ended`, `refused_input`, `closed_by_user` or `viewer_stalled` (a write to the viewer took
  over 5 s). Chrome's own dialogs are not in the pictures (they are browser UI), and none can be pressed in headless Chrome: that is
  `chrome_asked`, which ends the run. An "allow once" from the view was not built, because Chrome keeps its preferences in memory while it
  runs, so a pair written then would not be read and a restarted Chrome would lose the page and the sign-in.
- **What is and is not kept.** Nothing the viewer types and no picture is written to the record, the state, a log, a crash text or any file:
  the record holds only "view opened HH:MM" and "view closed HH:MM (reason)" (UTC), and a panic prints no payload while a view is open. The
  password goes from the dashboard through the viewer process and the worker to Chrome in memory only.
- **Limits to know.** Whatever the portal's origin asks Chrome to open for the configured scheme is launched, as when the user clicks it.
  While a view is open it is a remote control of the helper's Chrome, on the portal and sign-in pages only. The password passes through the
  dashboard and helper processes in memory. A Chrome policy that would launch the scheme by itself, or that blocks it, is shown as a
  `warning` in the status (read only, HKLM and HKCU, `Software\Policies\Google\Chrome` and `Chromium`, and each one's `Recommended`); the
  run goes on and Chrome decides. Downloads are denied. The profile keeps only the sign-in (cookie store and `Local State`) and the helper's own
  Preferences keys; it is scrubbed before each launch and after each run. Every path the scrub uses (`Default`, `Default/Network`, each kept
  file) is tested for a link first, and a link anywhere in the profile is refused before anything is read, cut or deleted. Autofill (addresses,
  cards) and crash reporting are off.
- **Not defended against.** The helper does not defend against code already running as the same Windows user. Such a process can race the
  link checks (swap `Default` during a scrub), put a link at the profile's parent folder, write its own view token, read the helper's or
  Chrome's memory, and copy the kept cookies. The view-pipe file's access list is inherited from `%LOCALAPPDATA%`.
- **Config**, `%LOCALAPPDATA%\agent-workstation\vpn.toml` (nothing of the university is in this repo; these are placeholders):
```toml
chrome = 'C:\Program Files\Google\Chrome\Application\chrome.exe'                # chrome.exe, below Program Files, Program Files (x86) or %LOCALAPPDATA%\Google\Chrome\Application
portal_url = "https://vpn.example.invalid/portal"         # https only, on portal_origin; the page the run opens
portal_origin = "https://vpn.example.invalid"             # the page with the two buttons, and the only origin the allow pair names
button1 = "Name of the first button"                      # the visible text, matched exactly
button2 = "Name of the second button"
# optional:
scheme = "f5-vpn"                                         # the VPN client's link scheme: f5-vpn, the default and the only one allowed
client_exe = "f5vpn.exe"                                  # the client's program name (default f5vpn.exe), matched by name and start time
signin_origins = ["https://login.example.invalid"]        # https sign-in pages (Okta, say): a password there waits; nothing is pressed there
```
  `button1` and `button2` come both or neither. With neither, the run is in manual mode: the helper presses nothing anywhere. Once the
  portal's page shows (after any sign-in) the state is `password_needed`, step `portal`, with the text "Signed in: tap the VPN buttons on the
  VPN page in the live view"; the view stays open on the portal (it still closes on leaving the portal and sign-in origins, after 10 minutes,
  or when the user closes it), and the run ends when the client's process starts (the view closes `run_ended`) or after 10 minutes.
  The tap text comes only after the main frame has stayed on the portal, with no password field, for 3 seconds; if the page later moves to a
  sign-in site, the run goes back to waiting and the 10 minutes start again. A new tab or popup on the portal's or a sign-in origin is shown
  in the view and takes the taps; a new tab on any other origin is closed at once ("a new tab on <origin> was closed" in the record). The
  view's input is dropped unless the main document is on one of those origins at the moment of the input.
- Files, in `%LOCALAPPDATA%\agent-workstation\`: `vpn.toml`, `vpn-token`, `vpn-view-token`, `vpn-state.json`, `vpn-last-start`,
  `vpn-view-pipe` (while a view's channel exists), `vpn-phone-alerts`, `vpn-chrome-marker` (only while a run's scrub is owed), `vpn-profile\` (Chrome's profile for this alone, never the
  normal one). In a `--features test-pages` build only, tests name another folder with `WORKSTATION_HELPER_VPN_DIR` and another lock (and
  pipe) with `WORKSTATION_HELPER_VPN_MUTEX`, and touch nothing real; a release helper reads neither.
- Test: `cargo test` covers every rule with fakes (and, on Windows, the pipe's access list and its two-way traffic). `cargo test --features
  test-pages --test vpn_chrome -- --ignored --nocapture --test-threads=1` (Windows, needs Chrome; set `WORKSTATION_HELPER_TEST_CHROME` for
  another path) drives real headless Chrome against local stand-in pages (`tests/vpn_pages/`, served from 127.0.0.1 and 127.0.0.2): a whole
  run, a password answered through `vpn view` and a search of the disk for what was typed, a portal page on another origin, and a launch from
  a frame on another origin (the run ends in `chrome_asked`), `Default` in the profile a junction to another profile, the worker killed with
  Chrome suspended (Chrome gone within 2 s), a pipe made beforehand and a channel file naming another process's pipe (no token sent),
  `mailto:` and `ms-settings:` links (nothing starts), and a user name, code and password typed through the view (the profile is searched
  as Chrome left it, then after the scrub). The stand-in link scheme `f5-vpn-test` is registered under HKCU for the test, removed after and checked gone;
  its handler starts a copy of `ping.exe` under another name as the stand-in client.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`; `tests/install_ps1.rs` runs install.ps1's
helper part on Windows in a scratch folder); `cargo build --release` on Windows. `cargo run --example page > page.html` prints the page
with a sample record. The version must be the `job` crate's (`tests/version.rs`); a release runs the tests before it builds the helper.
