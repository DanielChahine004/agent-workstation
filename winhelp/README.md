# Windows helper

`workstation-helper.exe` keeps the dashboard's address answering while Linux (WSL) is stopped. Windows only; Mac and Linux get nothing.

```
sign-in ─► Startup shortcut ─► workstation-helper.exe ─► hidden wsl.exe (keeps Linux running)
                                     │
            every 0.5 s: is vmmemWSL running? (a process snapshot; wsl.exe is never asked, it would start Linux)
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

## Actions
One: **Start Linux**, a tap on the page. The tap must carry the page's one-use token, the `X-Requested-By: workstation-helper` header, an
`Origin` equal to the `Host`, a Host that is this PC or its Tailscale name, and `Sec-Fetch-Site: same-origin` when the browser sends it.
The helper closes the port, then starts its hidden `wsl.exe`. Each tap is kept in `record.tsv` with where it came from (this PC, or
through Tailscale) and shown on the page.

By itself the helper does one thing: at its start (sign-in) it starts the hidden `wsl.exe`, as the old Startup entry did. It never
starts Linux again without a tap, never stops Linux, and takes no action from its command line. If Linux comes up without a tap, the
page names the program that started `wsl.exe` when it can tell.

What stays possible: any program running as you on this PC can read the page and post the tap, as it could run `wsl.exe` itself; the
helper adds no power it did not have. While Linux is down no Linux program runs to try.

## Files (`%LOCALAPPDATA%\agent-workstation\`)
`workstation-helper.exe`, `uninstall-helper.ps1`, and `helper\`: `record.tsv` (the record), `keeper.pid` (the hidden `wsl.exe`, so an
updated helper takes it over instead of adding a second), `helper.lock` (one helper at a time).

## Install, update, uninstall
`install.ps1` (the double-click download) fetches the exe and its `.sha256` from the release, checks it, stops a running helper (its
`cmd.exe` first), puts the new one in place, points the existing Startup shortcut at it and starts it:

```
conhost.exe --headless cmd.exe /d /c ""%LOCALAPPDATA%\agent-workstation\workstation-helper.exe" --port 8765 || wsl.exe --exec sleep infinity"
```

If the helper is missing or cannot start, `||` runs the old keeper; the helper exits 0 once its own `wsl.exe` runs, so the old keeper
never starts Linux behind a stop. If the download fails, the shortcut stays the old keeper. Uninstall: Settings > Apps > Installed apps >
"Agent workstation (Windows helper)"; it stops the helper, deletes its files and puts the old keeper back in the shortcut.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`); `cargo build --release` on Windows.
`cargo run --example page > page.html` prints the page with a sample record. The version must be the `job` crate's (`tests/version.rs`).
