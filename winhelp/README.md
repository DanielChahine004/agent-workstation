# Windows helper

`workstation-helper.exe` keeps the dashboard's address answering while Linux (WSL) is stopped, with one button: Start Linux. Windows
only; Mac and Linux get nothing.

```
sign-in ─► "keeps WSL running" shortcut ─► hidden wsl.exe sleep infinity      (as before the helper; the helper never touches it)
        └► "Windows helper" shortcut   ─► workstation-helper.exe
                                               │
              every 0.5 s: does the Linux machine run (process snapshot)? only if so, is the distribution in `wsl --list --running`?
                                               │
                 Linux down ─► listen on 127.0.0.1:<dashboard port> ─► page: "Linux is stopped", record, Start Linux
                 Linux up   ─► close the port ─► WSL's forwarding gives it back to the dashboard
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
- **Is Linux running?** First the process `vmmemWSL` (or `vmmem`): without it the Linux machine is down and nothing is asked. With it,
  `wsl.exe --list --running --quiet` (at most every 3 s, 10 s limit) says whether the distribution runs; that only reads, and the
  machine is up already. `vm_may_run` and `distro_running` in `src/lib.rs`.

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
to try. A device on the private network (Tailscale) can ask too, as it can open the dashboard. A program on this PC that asks for many
tokens can delay a tap by up to 60 s (at most 64 are open; a new one never pushes out a live one); idle connections cannot keep a
request out (at 16 open, the oldest that has sent nothing is closed).

By itself the helper starts nothing and stops nothing: at its start it only records that it started, it never stops Linux, and it takes
no action from its command line. If Linux comes up without a request, the page names the program that started `wsl.exe` when it can
tell.

A request is read within 5 s in all, its head at most 16 KB and its body at most 4 KB.

## Files (`%LOCALAPPDATA%\agent-workstation\`)
`workstation-helper.exe`, `uninstall-helper.ps1`, and `helper\`: `record.tsv` (the record; one that cannot be read is moved aside to
`record.tsv.damaged-<time>` and a new one started), `helper.lock` (one helper at a time).

## Install, update, uninstall
`install.ps1` (the double-click download) first writes the "keeps WSL running" shortcut exactly as before the helper. Then, apart from
it, the helper: it downloads `workstation-helper.new.exe` and its `.sha256`, checks the checksum and that the program answers
`--version`, and only then stops the running helper, waits for it to exit and puts the new one in place. It writes the helper's own
shortcut, `Agent workstation (Windows helper).lnk` in the Startup folder (`workstation-helper.exe --port 8765 --distro <default
distribution>`), starts it, and says whether it is running three seconds later. The helper is installed even when the install cannot
read the dashboard address (port 8765 then). If a download fails or does not run, a helper already installed stays as it was; with
none, nothing is installed and the PC works as before.

Uninstall: Settings > Apps > Installed apps > "Agent workstation (Windows helper)". It stops the helper and removes its shortcut, files
and entry, and nothing else. The C runtime is built in (`.cargo/config.toml`), so no Visual C++ runtime is needed; no administrator
right and no code signing.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`; `tests/install_ps1.rs` runs install.ps1's
helper part on Windows in a scratch folder); `cargo build --release` on Windows. `cargo run --example page > page.html` prints the page
with a sample record. The version must be the `job` crate's (`tests/version.rs`); a release runs the tests before it builds the helper.
