# Windows helper

`workstation-helper.exe` keeps the dashboard's address answering while Linux (WSL) is stopped. Windows only; Mac and Linux get nothing.

```
sign-in ─► Startup shortcut ─► workstation-helper.exe ─► hidden wsl.exe (keeps Linux running)
                                     │
            every 0.5 s: does the Linux virtual machine run? (a process snapshot; wsl.exe is never asked, it would start Linux)
                                     │
               Linux down ─► listen on 127.0.0.1:<dashboard port> ─► page: "Linux is stopped", record, Start Linux
               Linux up   ─► close the port ─► WSL's forwarding gives it back to the dashboard
```

- **Same address, no proxy.** WSL forwards the dashboard's port to `127.0.0.1` on Windows, and `tailscale serve` forwards the phone's
  address to that port. The helper listens there only while Linux is down, so the PC and the phone see its page at the usual address.
- **The dashboard's offline copy.** A browser that has seen the dashboard answers `/` from its service worker. Every helper answer
  carries `X-Workstation-Helper: stopped`; the dashboard page's status poll sees it and moves to `/winhelp/`, which the worker leaves
  alone. Every other address gets a 503, so the offline copy never stores the helper's page.
- **Back to the dashboard.** The page polls `/winhelp/state` every 2 s; an unmarked answer under 500 is the dashboard, and the page
  reloads to `/`.
- **Is Linux running?** The process `vmmemWSL` (WSL 2.x), or `vmmem` with `wslrelay` or `wslhost` beside it (older WSL; Windows Sandbox
  also shows `vmmem`). The exact list, from the Host Compute Service, needs administrator rights. `linux_from_names` in `src/lib.rs`.

## Actions
One: **Start Linux**. At the tap the page asks for a one-use token (`/winhelp/token`, good for 60 s) and sends it back with the
request. Both need the `X-Requested-By: workstation-helper` header, a Host that is this PC or its Tailscale name, and
`Sec-Fetch-Site: same-origin` when the browser sends it; the request also needs an `Origin` equal to the `Host`. Other websites are kept
out this way. The helper closes the port, then starts its hidden `wsl.exe`. Each request is kept in `record.tsv` with the address it
came through ("from this PC" or "over the private network"), shown on the page; `/winhelp/record` lists the whole record.

**The limit.** Starting Linux is the only thing a request can do, and any program on this PC can ask for it: it can read the page and
send the request as a browser does, as it could run `wsl.exe` itself. The helper cannot tell a person's tap from such a program, so the
record says "requested", not "tapped". It adds no power a program on this PC did not have, and while Linux is down no Linux program runs
to try. A device on the private network (Tailscale) can ask too, as it can open the dashboard.

By itself the helper does one thing: at its start (sign-in) it starts the hidden `wsl.exe`, as the old Startup entry did. It never
starts Linux again without a request, never stops Linux, and takes no action from its command line. If Linux comes up without a
request, the page names the program that started `wsl.exe` when it can tell.

A request is read within 5 s in all, its head at most 16 KB and its body at most 4 KB, and at most 16 connections are read at once.

## Files (`%LOCALAPPDATA%\agent-workstation\`)
`workstation-helper.exe`, `uninstall-helper.ps1`, and `helper\`: `record.tsv` (the record), `keeper.pid` (the hidden `wsl.exe`, so an
updated helper takes it over instead of adding a second), `helper.lock` (one helper at a time).

## Install, update, uninstall
`install.ps1` (the double-click download) fetches the exe and its `.sha256` from the release and checks it. It then stops the running
helper and waits for it to exit, puts the new one in place, writes the Startup shortcut and starts it:

```
conhost.exe --headless cmd.exe /d /v:on /c "set e=9009& cd /d %LOCALAPPDATA%\agent-workstation && (.\workstation-helper.exe --port 8765 & set e=!errorlevel!) & (set f=) & (for %c in (5 193 216 225 1260 4551 9009) do @if !e!==%c set f=1) & if defined f wsl.exe --exec sleep infinity"
```

The old keeper (`wsl.exe --exec sleep infinity`) runs only when the helper could not be started at all: missing, not a program, or
blocked. A helper that ran and ended, or was killed, starts nothing, because starting Linux is a request's job. The line holds no quotes
inside, so a space in the profile folder is no problem.

The shortcut is written even when the install cannot read the dashboard address (port 8765 then). If a download fails, a helper
already installed stays as it was; with none, the shortcut runs the old keeper. Uninstall: Settings > Apps > Installed apps > "Agent
workstation (Windows helper)". It stops the helper, deletes its files and puts the old keeper back in the shortcut.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`; `tests/install_ps1.rs` runs install.ps1's
parts on Windows); `cargo build --release` on Windows. `cargo run --example page > page.html` prints the page with a sample record. The
version must be the `job` crate's (`tests/version.rs`); a release runs the tests before it builds the helper.
