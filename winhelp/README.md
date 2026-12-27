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
Okta on the phone, and nothing here can do that for them. The helper never types into a field and never reads one's value. It looks for a
password field as a best effort (see "The password stop" below) and, if it sees one, stops and says "Sign in in the helper's Chrome window on the PC (in person or through Chrome Remote Desktop on your phone). The remote view may drop when the VPN connects; the dashboard shows the result." Passwords and cookies
stay in Chrome's own profile. **If Chrome shows "Open ...?" during sign-in, always press Cancel; never tick "always allow".** (The helper takes the page away from that dialog itself; see "Chrome's own dialog".)

```
phone / dashboard tap ─► dashboard (WSL) writes vpn-token, runs  workstation-helper.exe vpn start --token HEX      (returns in about 1 s)
                                         └► detached  vpn run:  Chrome (own profile, DevTools over a pipe, no port)
                                              open ─► okta (wait for button 1) ─► tunnel (press 1) ─► start (press 2)
                                              ─► client (the VPN client's link goes to Windows) ─► check (a stub: "not checked")
```
- `vpn start --token HEX`: starts a run, or says one is going. Exit 0 started or already running; 3 token refused; 4 too soon; 5 failed.
- `vpn inspect --token HEX`: the same token, one-run lock, 10 minute gap and record rules as `vpn start`, and the same steps up to catching the
  link (every origin and ordering rule above holds), but it never hands the link to Windows: it runs a separate worker (`vpn run-inspect`) built
  on a platform type that has no hand-over call, so the call cannot be reached (doc tests that do not compile show it). `vpn.toml` needs no
  `handoff_pattern` for it (it is how one is learned). The link becomes a **shape** and is dropped at once: it is never written to the state
  file, record, stdout, stderr or a temp file (Chrome's own profile is Chrome's). The shape goes to `vpn-shape.json` beside the state file and
  the state ends `inspected` (`do` names the file). The shape writes **nothing of the link but what the config names**: the scheme; the host only if it is the portal's host or a host
  the config names (the portal, a sign-in origin, the start page), else `<kind,length>`; a port only if it is digits; a path segment or key name
  only if it is in `inspect_words` (a list in `vpn.toml`; empty by default, so every one is `<kind,length>`); every value as `<kind,length>`
  (`digits|hex|base64ish|hostname|path|other`). A link with no `//` writes no literal host. It keeps key order and repeats, and how the link
  arrived: `direct` or `redirect` (302). **List in `inspect_words` only the words F5's public documentation names**, and **read `vpn-shape.json`
  before you share it**: the file's first key and the status line's `do` say so. For each main document from button 1 to the link it also lists
  the number of frames and each frame's origin as `same-origin`, `signin` or `<other>` (no content, no hosts). The shape file also holds the
  scheme's Windows handler: the one Windows will use (`UserChoice`, else `HKCU\Software\Classes\<scheme>`, else `HKCR\<scheme>`; read only), as
  the program's file name (the text after the last `\` or `/`; a folder is never kept), whether `%1` is in double quotes, and which of the three it was found in; not its path or command
  line. Before every real hand-over the same check runs on that handler; one that does not
  put `%1` in double quotes refuses it (state `failed`, step `client`). The shape file also has `pattern`: a `handoff_pattern` that this very link
  matches (see "The link"), made only of what the shape keeps and, for each value, a class and a length range (about 3/4 to 5/4 of the length
  seen, plus one); or `null` with `pattern_note` saying why there is none (a host the config does not name, a path segment or key name that is not in `inspect_words`, a value that
  is empty, starts with `-` or has a character the format cannot hold, a fragment). **It is never taken by itself**: the user reviews it, and puts it in
  `vpn.toml` by hand.
- `vpn status`: one JSON line from `vpn-state.json`; every field always present: `state` (`idle|running|handed_over|failed|sign_in_needed|refused|inspected`),
  `step` (`open|okta|tunnel|start|client|check|null`), `since`, `handed_over_at`, `ends_at` (`handed_over_at` + 36000), `error`, `do`, `run`, `waiting` (true while the worker is alive and the state may change: `running`, and `sign_in_needed` while it waits for the user; false once the run is over).
  Exit 0, or 1 when any of these fails: the state file exists and cannot be read; the last-start file cannot be read; the record cannot be
  opened (when a dead worker is to be written down); the check of the worker's process cannot be made; the state file or record cannot be
  written (same case); the run lock cannot be taken. The line is printed on stdout only with exit 0; with exit 1 stderr says which. (If the folder itself cannot be found, every `vpn` command exits 5.) It is true to the worker: a `running` state whose worker is gone (the run lock is
  free, and the worker's process is not just starting, see "The gap") is printed as `failed` ("the worker ended without finishing") and
  written so, to the state file and the record. It touches nothing else.
- **`handed_over` means Windows accepted the VPN client's link (ShellExecute), no more.** Whether the tunnel then came up is not checked yet
  (the `check` step is a stub that says "not checked"). A refused start (`refused`) is printed only; it never changes `vpn-state.json`, which
  always describes the last run.
- **The token.** The dashboard writes a random token to `vpn-token` just before `vpn start --token HEX`. `start` accepts it only if it equals the
  file's content and the file is under 30 s old; the file is deleted when read, so a token is good once. A wrong, missing or stale token
  gives exit 3 and state `refused` (in the printed line), with the reason in `error`. The token is never written to the record, the state file or stdout.
- **The gap.** At most one run at a time (the named mutex `Local\AgentWorkstationVpn`; a second start prints the state, as `running`, and
  changes nothing), and at least 10 minutes between starts (exit 4, "next start allowed in N s"; state unchanged), except that a last run
  which failed before the Okta step (no page action: no config, no handler, a policy, Chrome did not start) leaves no wait. Every other failure keeps it (see "Which failures keep the wait"). The wait is kept across processes as the last start's wall time, its process id and the
  worker's (`vpn-last-start`), because a monotonic clock does not survive a process. A clock set back restarts the 10 minutes from the time seen;
  a clock set forward ends the wait early. A start that finds `running` with no live worker marks that run `failed` ("the worker ended
  without finishing") and goes on. In plain words: **any program running as the user can write the token file and start one run per
  10 min; Okta still asks.**
- **The record.** `helper\record.tsv` (the helper's record) gets one line per step and result, such as "VPN sign-in started (run 3)". If the record
  cannot be opened the start is refused (exit 5): a run never goes unrecorded. The helper that serves the page reads the record only
  when it starts, so VPN lines appear on its page after its next restart.
- **The page is hostile.** Anything Chrome can reach (a redirect, an iframe, a compromised portal, an injected script) is treated as an attacker
  trying to steer the VPN client's command line, to get buttons pressed on another origin, or to write its own data into the helper's files.
  - *The link: a full pattern.* Windows gets a link only if it matches `handoff_pattern` whole; with none set every link is refused (the run
    fails at the link with a fixed text). The pattern is made, after review, from the one real link that `vpn inspect` reads; the repo carries
    none. It fixes the scheme (`handoff_scheme`), the host, the exact path and the exact keys, each once, in order. For each key, a literal
    value, `@host` (a host value: compared in lower case, any `%` refused), or a value shape `[class:min-max]`: one class of `digits` `[0-9]`,
    `hex` `[0-9a-f]`, `alnum` `[A-Za-z0-9]`, `token` `[A-Za-z0-9_-]`, with a length of 1 to 512. A missing, extra, repeated or reordered key
    refuses the link. A value never starts with `-` (in any class). The host is compared in lower case and the link handed over is the
    lower-cased form that was checked. Nothing is decoded: no value or path can hold `% & ; = @ # ? /` (raw or encoded), so a real link whose values need one of
    them is not covered by this format, and `vpn inspect` then gives no pattern for it. At most 2048 bytes. A made-up example, as one line of
    `vpn.toml`:
    `handoff_pattern = "f5-vpn://vpn.example.invalid/connect/start?server=@vpn.example.invalid&sid=[hex:20-32]&n=[digits:1-3]&mode=plain"`.
    `handoff_hosts`, `handoff_keys` and `handoff_host_keys` are gone (the pattern holds them); a config that names them is refused as an unknown key.
    `handoff_scheme` must be a custom scheme: `http`, `https`, `file`, `javascript`, `data` and the like are refused, and so is a scheme with no
    Windows handler registered (checked before Chrome starts), and a handler that does not put `%1` in double quotes (checked before every hand-over).
    The helper cancels Chrome's own navigation to the link, so only the helper hands it over: the thread that reads Chrome's events sends
    `Page.navigate about:blank` the moment an event names the scheme (a requested navigation, a request, a window opened with it), whatever the run is
    doing (see "Chrome's own dialog" below), and taking the link also sends `Page.stopLoading` and `about:blank`.
  - *Which link counts: one that the portal itself could have given.* Judging who asked for a link failed three reviews, so the rules make it not
    matter. After button 2 the helper accepts one link, and only if all three hold. **1. One tab, never off the portal**, read from Chrome's ordered
    events (`Target.setDiscoverTargets` is on from the launch): any page target besides the one tab (a pop-up, a new window) fails the run at once
    with a fixed text, and the window is closed; from button 1 the main frame commits only documents on `portal_origin` or a `signin_origins` origin
    (`about:blank`, `blob:` and `data:` documents are not; the one exception is the commit of the helper's own cancel, the `about:blank` whose loader id the helper's own `Page.navigate` call returned, which is also never counted as a lost look), and a commit anywhere else fails the run as soon as its event is read, even if the page is
    back by the next poll; a redirect chain toward the link with any hop off `portal_origin` is refused (from `Network.requestWillBeSent` and its
    `redirectResponse`). **2. No frame from another origin, at any time in this document**: child frames belong to the main document that is current, and are
    dropped at each main-frame commit (Chrome runs with `--disable-features=BackForwardCache`, so an old page is not kept with its frames). A frame
    from another origin sets a flag for the document; the flag is never cleared until the next main-frame commit, so a link while it is set is
    refused even if the frame has gone. An out-of-process `iframe` target is **not** dropped at the commit (the old page's frame may still run in
    `pagehide` and send the top frame to the link while the page leaves for a clean one): it counts until its own `Target.targetDestroyed`.
    `Page.getFrameTree`, read after the link, is checked too; by then the reader thread has usually sent the page to `about:blank`, so that read often shows an empty tree, and the refusal of a link with a foreign frame rests on the flag and `iframe` targets above, set when the frame appeared, not on the tree. A page with such a frame is told so in the state (`do`: "The VPN page embeds a frame
    from another site; this helper will not reconnect it. Use the VPN client."). An event that can carry a main-frame navigation, a document
    redirect or a window opened with the link (a requested navigation, a document request or one naming the scheme, a window or frame target) and
    is over 256 KB is not dropped unread: the run fails with a fixed text, because a redirect chain not seen whole is not clean. A large event of a
    kind that cannot (a script's 300 KB POST, a frame going away) is dropped and counted in the record line; an event of these kinds that cannot be
    parsed fails the run too; a lone surrogate in a page's text (a frame's name) is replaced, not an error. **3. The full pattern** above. Besides, exactly
    one link: a different second link, before, with or after it (a 1 ms flood, say), fails the run; the same link twice is one.
    **What is left.** With those three, a foreign page can at most cause a link of the portal's own shape to the configured host. The one harm
    that stays possible is **a session code that is not the user's**: it could sign the user in to the same VPN server under another session.
  - *Origins.* `start_url` must be `https`. Before every press, and inside the same script, the main frame's origin (read from Chrome, not from the
    page) must equal `portal_origin`; on any other origin, including those in `signin_origins`, nothing is pressed. Before button 1 the run waits on any
    origin (the start page may pass through others); only a second tab is a fault then. **From button 1**, a commit of the top document on an origin
    that is neither `portal_origin` nor a `signin_origins` one (or on `about:`, `blob:`, `data:`) fails the run as `failed` ("the VPN page moved to a
    page that is not on the VPN site or a sign-in site"), judged from Chrome's events as they arrive, not from where the page is at a poll; on a
    `signin_origins` origin it only waits and presses and types nothing (see "Sign-in needed"). A build for tests (`--features test-pages`, never a release build, and no
    environment variable except for the one test below) may also take `http` and `file`. A test-only switch, `WORKSTATION_HELPER_TEST_ALLOW_POPUPS`,
    exists only in a `test-pages` build and starts Chrome with its pop-up blocker off, to show the run refusing a window.
  - *Page data.* Every script runs in an isolated world, so a page that replaces built-ins cannot reach it. Only fixed texts reach the state file and the
    record: never a page's exceptions, values, titles or URLs. The record keeps the link's host, which is on the allowed list, and the link
    itself is never kept. Every stored text is cut at 200 characters.
  - *Origin and password are read together.* One script returns the page's origin and whether a password field shows, and the origin is checked
    against the main document of Chrome's ordered events; if a commit landed in between, the page is read again (up to 5 times, counted, then
    taken as "no password now"). A sign-in page that comes at once, or after 20 or 470 ms, is not taken for the portal (60 of 60 real-Chrome runs
    went on to the hand-over after the sign-in page; the earlier build stopped there).
  - *The password stop is best effort.* A visible `input` with `type=password` (any case) or `autocomplete=current-password` is looked for in the
    main frame, in open shadow roots and in same-origin iframes, and `position:fixed` ones are found. A password field in a cross-origin iframe, in a
    closed shadow root, or drawn as something that is not an `input`, is not seen. **That is safe because the stop is not what protects the
    sign-in**: nothing is pressed or typed off the portal, and the helper never types at all, so a sign-in page it does not recognise is only
    waited on until the step's limit (or, after button 1, ends the run if it is not a listed sign-in origin).
  - *Pages that change under a script.* A script the page navigated under (Chrome's error -32000, or a lost context) is counted and the page
    is looked at again at the next poll; more than 20 in a run ends it as `failed` with a fixed text. A press that was lost is never repeated blindly: the page is
    read again first; if the next step's button (or the link) is shown the run goes on, if the same button is still shown it is pressed once more
    (at most once, else `failed`). The counts, and no page text, are in the record line.
  - *Limits.* The whole run has 300 s in all, on the monotonic clock, from the worker's start: the launch, every DevTools call, the first load of a
    slow start page (a 12 s page is fine) and the close each get what is left of it (a close gets at least 2 s, so the run's end does not leave
    Chrome behind; the ask and the wait for the process share that limit, so a close ends within the run's end plus 2 s). A certificate error on any load ends the run as `failed`. If `Browser.close` is not answered in time, Chrome's process is ended
    by its handle. Each step also has its own limit (300 s for the first button, 60 s for each later step).
    The call to Windows (ShellExecute) runs on a thread with a limit of 10 s, and no more than the run has left of its 300 s. If it does not
    return, the state is `handed_over` with the error "the VPN client may have been opened" (Windows may have opened it); the 10 minute wait
    stays. The state write after a hand-over, on both paths (the call returned, or did not answer in time), is one function and is tried three times;
    if all fail, the record says so and the run is `failed` with that text.
  - *`vpn status` and `vpn start` together.* `status` takes the run lock, reads the state again under it, and keeps the lock through any write, so
    a worker that finished between status's first read and its lock is not marked failed. `start` tries the lock again for up to 2 s (every
    100 ms) before it decides a run is going, so a status poll that holds the lock for a moment is not taken for one. A start that has the lock
    reads the state again under it. A real run's lock, held longer, still makes `start` answer `running` (after the 2 s). Dashboard polls come every 2 to 3 s.
  - *Which failures keep the wait.* The 10 minute wait is kept after every failure of a run that got to the Okta step (the start page was opened, so
    the user's phone may have been asked): a timeout, a certificate error, a refused link, a button that was not there, the page leaving the VPN site,
    a lost press, a dead worker, the lost-context cap (more than 20 lost script contexts), a link asked for before the first button. It is not kept after a
    failure before that step (no config, no handler for the scheme, a policy, Chrome did not start).
  - *A link before button 1.* A page that asks for the link before the first button was pressed ends the run as `failed` with "the link came before the
    button was pressed", and the wait stays. The helper's own `about:blank` is not a lost look. Counts of links asked for before the first button, and of
    links asked for from a frame that is not the main one, are in the record line (and so in `vpn inspect`'s). A link from a hidden same-origin `iframe`
    ends the run as "the page left the VPN site" (the reader thread has sent the page away), and is counted, not taken.
  - *A record that cannot be written after the hand-over* does not change `handed_over` to `failed`: the state stays `handed_over` and its `error`
    says "the record could not be written"; after a ShellExecute that did not answer in time the `error` is "the VPN client may have been opened; the record
    could not be written".
- **Sign-in needed.** A password field on a `signin_origins` origin is **waited on**: the state is `sign_in_needed`, nothing is pressed or typed,
  and the run keeps watching, so it goes on when the user has signed in and the page is back on the portal. A password field on the portal or on
  any other origin **stops** the run: state `sign_in_needed`, Chrome open for the user. Either way Chrome never stays open past the run's time (300 s
  for `vpn start`, 600 s for `vpn inspect`, monotonic): at the limit Chrome is closed, the profile wiped, and the state is `sign_in_needed` if a
  password field was ever seen, else `failed`. That final `sign_in_needed` has `waiting` false and `vpn status` leaves it as it is. A start meanwhile answers with the state. Once the password field has gone (the sign-in was done), a later refusal is `failed` with its own text, not
  the sign-in text. A `sign_in_needed` that is still `waiting` but whose worker has died (the run lock is free) is shown as `failed` ("the worker ended without finishing"),
  as for `running`.
- **The profile** (`vpn-profile\`, the user's decision of 27 Dec: keep the sign-in, wipe the rest). It persists between runs, so a later reconnect
  needs only the Okta approval. **An allow-list**: before every launch and after every run and inspect (once Chrome's process has ended, asked of its
  handle; it gets up to 10 s after its pipe closes), everything in the profile folder (Chrome's user-data root) is deleted except `Local State` (the key
  that opens the cookies), `Default/Network/Cookies` and `Default/Network/Cookies-journal`, and `Default/Preferences`, which is cut to the helper's own keys
  (`credentials_enable_service`, `profile.password_manager_enabled`). Nothing else is kept, whatever Chrome adds in a later version: not
  localStorage, sessionStorage, IndexedDB, the Cache API, service workers, the File System API, History, Favicons, Web Data, `Login Data` or a
  folder not named here. A link (symbolic link or junction, any reparse point) is looked for before any write: the profile folder, `Default`,
  `Default/Preferences` and `Default/Preferences.new` are checked first (`lstat`, so a link is seen, not followed), and a link is an error with nothing written (with
  `Default` linked to another folder, that folder's `Preferences` stays as it was). The temporary file is made fresh (`create_new`, which does not
  follow a link) and renamed over `Preferences`. Below that, a link found on the way down is never followed or deleted: it is an error, as is a name that cannot be deleted or a Chrome that has not ended; the message names only the first two
  components of a path (deeper names carry the origins a page used). **What stays on disk: the cookie store (the session cookies of the VPN and sign-in
  sites, and any cookie a page sets, with its host and name), `Local State` and `Preferences` (the helper's keys only). The cookies are readable by any
  program running as the user, as in the normal Chrome.** Tested by a page that plants a secret and its origin through cookies, localStorage,
  sessionStorage, IndexedDB, the Cache API, a service worker, the File System API, history, the title, a favicon and a form: afterwards the
  4 files left hold both only in the cookie store, and a second run still finds the cookie.
  **A run that dies leaves its marker**: `vpn-chrome-marker` (Chrome's process id) is written before Chrome starts and removed only after a scrub has
  finished. `vpn status` and `vpn start` that find it scrub the profile first, if no run holds the run lock and Chrome's process is gone.
  Before every launch `Preferences` gets every `allowed_origin_protocol_pairs` entry removed (with one, Chrome starts the client with no dialog),
  `credentials_enable_service = false` and `profile.password_manager_enabled = false`; Chrome runs with `--disk-cache-size=1 --media-cache-size=1
  --disable-features=BackForwardCache`.
  **Chrome's own dialog.** `protocol_handler.excluded_schemes` does nothing in Chrome 159 (it is not set), no command-line switch or feature turns the
  "Open ... / Cancel" dialog for a custom scheme off (the sandbox ones, `--disable-sandbox-external-protocols`, cover sandboxed frames only), and
  no DevTools event fires for the dialog itself or lets the request be paused (`Fetch` does not see custom-scheme navigations).
  What works, and what is not promised:
  - The thread that reads Chrome's events navigates the tab to `about:blank` (or closes a window opened with the link) in the same moment it reads
    an event that asks for **any external scheme**: every scheme that is not `http`, `https`, `about`, `blob`, `data`, `file`, `javascript`, `view-source`,
    `filesystem`, `ws`, `wss` or one of Chrome's own (`chrome`, `chrome-error`, `chrome-extension`, `chrome-untrusted`, `chrome-search`, `devtools`). The
    config's scheme list (`handoff_scheme`) now decides only which scheme `vpn inspect` records as the link and which one a run hands over; it
    decides nothing about what is cancelled. Another scheme is counted (`other_schemes` in the shape file; the record line's "other schemes"), never taken.
  - **Frames of other sites.** Chrome runs another site's frame in its own process (an out-of-process frame), whose events do not reach the page's
    DevTools session. The helper therefore turns on `Target.setAutoAttach` (`flatten`, `waitForDebuggerOnStart: false`) on the page and on each frame
    target it meets, and enables `Page` and `Network` on them, so a frame's request for a link reaches the same reader thread, which cancels from there. Site
    isolation is not turned off (`--disable-site-isolation-trials` is not used). A request from a frame target is read as a frame's, never as the main frame's:
    the rules about a foreign frame (it is foreign, a link while one is on the page is refused) are unchanged. Before this a link asked for by
    a cross-site frame left the dialog up until the run's time ended (126.8 s of a 130 s run).
  - **The cancel does not stop**: once a link was cancelled, the page is sent to `about:blank` every 200 ms until Chrome ends (before: five times in the first
    second, while later dialogs stayed up 2.2 to 2.9 s and a page busy in `pagehide` kept one up 9.5 s). Any page target but the one tab (a window the page
    opened) is closed at once, whatever its address: `window.open` raises the dialog with no event that names the link. Chrome's reader thread cannot
    be asked to wait, so the dialog is **not prevented**.
  - **What remains: Chrome's dialog ("Open handler?") may show for a moment on each way a page can ask (an address, a 302, a meta refresh, a script
    click, `window.open`, an iframe, a form post, a cross-site frame's link, an unlisted scheme from the page and from a frame, a page busy in
    `pagehide`), in each state tried; pressing "Open handler" in that time would start the VPN client with the page's link.** Only a click exactly on
    "Open handler" does that (below); a stray click, Enter or Space does not.
  Measured on Chrome 159, headed, `tests/vpn_chrome.rs`, 20 runs per way and state, a UI Automation poller of about 50 ms that sees a "Cancel"
  button come and go (a dialog shown for less than the poller's step is not seen): @@TABLE@@
  **Input on the dialog** (`tests/vpn_pages/dialog_keys.ps1`, plain Chrome with a scratch profile and a test scheme under `HKCU`, the helper not involved;
  input made with `SendInput` as Chrome Remote Desktop's touch-as-click and on-screen Enter would arrive; Chrome Remote Desktop itself was not opened;
  the script sends nothing unless the test Chrome is the foreground window and the point is over its window): Enter, Space and a click on
  "Cancel" end on Cancel (the default button holds the keyboard focus); a click in the gap between the buttons, and one on the text above them, change
  nothing; a click exactly on "Open handler" starts the handler (the control that shows the harness can see it). Nothing tried makes Enter or Space land on Open.
  Downloads: `Browser.setDownloadBehavior` is set to `deny` (with events on), so a page's download never reaches the user's Downloads folder; attempts are
  counted (`downloads` in the shape file; "downloads refused" in the record line). `vpn inspect` also records, as counts and yes/no only (no name, value,
  host or address): links asked for before button 1 and from a frame, other schemes, downloads, cross-site frames on the portal page and on a sign-in
  page, whether the sign-in page asked for a password on this visit (`password_asked`), and for the cookies in the browser at the end the number of
  session-only ones and, for each dated one, whole days to expiry (rounded down; -1 if already out of date) with its host as "portal host", "sign-in
  host" or "other host" (`cookies`; at most 64 listed, `dated_total` is the full count). That tells whether a later reconnect can need only the phone approval.
  The helper also refuses to start (state `failed`, a fixed text) if a Chrome policy would launch the client by itself, or cannot be read:
  `AutoLaunchProtocolsFromOrigins` (JSON, one value) naming any listed scheme, or `URLAllowlist` (numbered values in its subkey, or one JSON
  value) with an entry for a listed scheme or for a configured host (a host-only entry, a parent domain and `*` count), read in HKLM and HKCU, under
  `Software\Policies\Google\Chrome` and `Software\Policies\Chromium`, and each one's `Recommended` key (read only).
- **The user away from the PC** (spec_vpn_fix6.md, Away). The route to the helper's Chrome window is Chrome Remote Desktop on the phone (the built-in
  Remote Desktop host stays off; no agent opens a remote view). The helper never types and stores no password: a password asked for needs the user's
  own hands on the helper's Chrome window, in person or through that view, and the status says so (`do`, above). **The helper does not depend on the view**:
  the run, the hand-over and the final state need no viewer, and if every viewer has gone the result is still written for the dashboard (the remote
  view may drop when the VPN connects). Before a headed Chrome starts, the helper reads the session state it runs in (`WTSQuerySessionInformation`,
  class `WTSSessionInfoEx`: the session id, the connect state and the lock flag; never a timeout). **Locked screen**: the run ends at step `open` as
  `failed` with "The PC is locked: unlock it in Chrome Remote Desktop first.", Chrome not started, and no 10 minute wait is left (nothing was done).
  **Session not active** (disconnected, or the services session): `failed` with "the PC's screen session is not available", the same way. The decision is
  a pure function, unit-tested on the numbers Windows gives; the real query was run in an unlocked session and read it as usable. **Not run live**: a
  locked screen (`LockWorkStation` cannot be undone by the helper's tests, and the lock flag's value for a locked session is from Microsoft's
  documentation, not seen here) and a disconnected session (`tsdiscon` would sign the user out: not run). A `headless = true` run does not ask.
- **Config**, `%LOCALAPPDATA%\agent-workstation\vpn.toml` (nothing of the university is in this repo; these are placeholders):
```toml
chrome = 'C:\Program Files\Google\Chrome\Application\chrome.exe'
start_url = "https://vpn.example.invalid/portal"          # https only
portal_origin = "https://vpn.example.invalid"             # the page with the two buttons
button1 = "Name of the first button"                      # the visible text, matched exactly
button2 = "Name of the second button"
# optional:
handoff_pattern = "f5-vpn://client-host.example.invalid/connect?server=@client-host.example.invalid&session=[token:16-40]"  # the one link shape to hand over; none: every link refused
signin_origins = ["https://login.example.invalid"]        # sign-in pages (Okta, say): nothing is pressed there
inspect_words = []                                        # path segments and key names that vpn inspect may write as they are: F5's public documentation only
handoff_scheme = "f5-vpn"                                 # the scheme of the VPN client's link (default f5-vpn); a custom scheme only; a list, ["f5-vpn", "f5-epi"], names the schemes `inspect` records and the first is the one handed over; every external scheme is cancelled whatever this says
headless = false                                          # default false: Chrome is visible at the PC
```
- Files, in `%LOCALAPPDATA%\agent-workstation\`: `vpn.toml`, `vpn-token`, `vpn-state.json`, `vpn-last-start`, `vpn-chrome-marker` (only while a run's scrub is owed), `vpn-profile\` (Chrome's profile for
  this alone, never the normal one). Tests name another folder with `WORKSTATION_HELPER_VPN_DIR` and another lock with
  `WORKSTATION_HELPER_VPN_MUTEX`, and touch nothing real.
- Test: `cargo test` covers every rule with fakes. `cargo test --features test-pages --test vpn_chrome -- --ignored --nocapture` (Windows, needs
  Chrome; set `WORKSTATION_HELPER_TEST_CHROME` for another path) drives real Chrome against local stand-in pages (`tests/vpn_pages/`, served from
  127.0.0.1), some of them hostile, with a stand-in link scheme, `f5-vpn-test`, registered under HKCU for the test, removed after and checked gone.

## Build and test
`cargo test` (any system: the Windows calls are behind the `Platform` trait, in `src/win.rs`; `tests/install_ps1.rs` runs install.ps1's
helper part on Windows in a scratch folder); `cargo build --release` on Windows. `cargo run --example page > page.html` prints the page
with a sample record. The version must be the `job` crate's (`tests/version.rs`); a release runs the tests before it builds the helper.
