//! `workstation-helper [--port N] [--data DIR]`: the Windows helper (lib.rs). `--wsl-check` says whether it can work here (every WSL
//! distribution is WSL 2) and exits; the install asks it before it starts the helper. Its own Startup shortcut runs it at
//! sign-in, beside the one that keeps WSL running, which it never touches. It takes no action from its command line: the one action,
//! Start Linux, is a request from its page (README, "Actions").
//!
//! Exit codes: 0 when it ends, or when another helper already runs; 2 bad arguments, or not Windows; 3 it could not set up (its data
//! folder or lock); 4 `--wsl-check` found a reason the helper cannot tell whether Linux runs. None of them changes anything for Linux: the helper is not in the path that keeps it running.
#![cfg_attr(windows, windows_subsystem = "windows")]

const USAGE: &str = "usage: workstation-helper [--port N] [--data DIR] | --version | --wsl-check | vpn start --token HEX | vpn status | vpn view --token HEX";

struct Args {
    port: u16,
    data: Option<std::path::PathBuf>,
    wsl_check: bool,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut a = Args { port: 8765, data: None, wsl_check: false };
    while let Some(x) = it.next() {
        match x.as_str() {
            "--version" => {
                println!("workstation-helper {}", workstation_helper::VERSION);
                return Ok(None);
            }
            "--port" => {
                let v = it.next().ok_or("--port needs a number")?;
                a.port = v.parse().map_err(|e| format!("--port {v:?}: {e}"))?;
            }
            "--wsl-check" => a.wsl_check = true,
            "--data" => a.data = Some(it.next().ok_or("--data needs a folder")?.into()),
            _ => return Err(format!("unknown argument {x:?}\n{USAGE}")),
        }
    }
    Ok(Some(a))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("vpn") {
        std::process::exit(vpn_main(&args[1..]));
    }
    let a = match parse(std::env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => return,
        Err(e) => {
            eprintln!("workstation-helper: {e}");
            std::process::exit(2);
        }
    };
    std::process::exit(if a.wsl_check { wsl_check() } else { run(a) });
}

#[cfg(not(windows))]
fn wsl_check() -> i32 {
    println!("runs on Windows only");
    2
}

/// Prints whether the helper can work here, on stdout (the program has no console; the install reads its output).
#[cfg(windows)]
fn wsl_check() -> i32 {
    match workstation_helper::win::wsl2_check() {
        Ok(()) => {
            println!("ok: every WSL distribution is WSL 2");
            0
        }
        Err(e) => {
            println!("{e}");
            4
        }
    }
}

#[cfg(not(windows))]
fn run(_: Args) -> i32 {
    eprintln!("workstation-helper: runs on Windows only");
    2
}

#[cfg(windows)]
fn run(a: Args) -> i32 {
    use std::os::windows::fs::OpenOptionsExt as _;
    use workstation_helper::{helper::Helper, now, record::Record, serve, win::Windows};
    let data = match a.data {
        Some(d) => d,
        None => match std::env::var_os("LOCALAPPDATA") {
            Some(l) => std::path::PathBuf::from(l).join("agent-workstation").join("helper"),
            None => {
                eprintln!("workstation-helper: LOCALAPPDATA is not set; give --data");
                return 3;
            }
        },
    };
    if let Err(e) = std::fs::create_dir_all(&data) {
        eprintln!("workstation-helper: cannot make {}: {e}", data.display());
        return 3;
    }
    // one helper at a time: the lock file is opened with no sharing and held for the helper's life
    let lock = data.join("helper.lock");
    // fallback: the name binds the lock file for the whole run, it is not thrown away
    let _held = match std::fs::OpenOptions::new().create(true).truncate(false).write(true).share_mode(0).open(&lock) {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(32) => return 0, // ERROR_SHARING_VIOLATION: another helper runs
        Err(e) => {
            eprintln!("workstation-helper: cannot open {}: {e}", lock.display());
            return 3;
        }
    };
    // a record that cannot be kept is no reason to stop: the helper runs with one in memory and says so on the page (review 3)
    let (record, aside) = Record::open_or_memory(data.join("record.tsv"), now());
    let mut h = Helper::new(Windows::new(), record, a.port);
    let n = h.now();
    h.begin(n);
    if let Some(why) = aside {
        h.problem(now(), why);
    }
    let bind = format!("127.0.0.1:{}", a.port);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve::run(&mut h, &bind, &|| false)));
    if let Err(p) = ran {
        let why = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown".into()); // fallback: a panic payload that is not text is named unknown
        h.problem(now(), format!("the helper stopped after an internal error ({why}); sign out and in to restart it"));
    }
    0
}

/// `vpn start --token HEX | view --token HEX | status | run`: the VPN reconnect (vpn.rs; README, "VPN reconnect"). Prints one status line.
/// Exit codes: 0 done (also a run already going); 1 `status` cannot read the state or last-start file, open the record, check the worker or take the lock; 2 bad arguments, or not Windows; 3 the token was
/// refused; 4 too soon after the last start; 5 any other failure. `run` is the detached worker `start` begins; it is not for typing.
fn vpn_main(args: &[String]) -> i32 {
    use workstation_helper::vpn;
    let usage = "usage: workstation-helper vpn start --token HEX | vpn view --token HEX | vpn status";
    let dirs = match vpn::Dirs::from_env() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("workstation-helper vpn: {e}");
            return 5;
        }
    };
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["status"] => match vpn_status(&dirs) {
            Ok(s) => {
                println!("{}", s.line());
                0
            }
            Err(e) => {
                eprintln!("workstation-helper vpn: {e}");
                1
            }
        },
        ["start", "--token", t] => vpn_start(&dirs, t),
        ["view", "--token", t] => vpn_view(&dirs, t),
        ["run"] => vpn_run(&dirs),
        _ => {
            eprintln!("workstation-helper vpn: {usage}");
            2
        }
    }
}

/// The state line, true to the worker (a `running` state whose worker is gone is `failed`).
#[cfg(windows)]
fn vpn_status(dirs: &workstation_helper::vpn::Dirs) -> Result<workstation_helper::vpn::Status, String> {
    workstation_helper::vpn::status(&mut workstation_helper::winvpn::WinVpn::new(), dirs)
}

/// Off Windows no worker can exist, so the state file is all there is to read.
#[cfg(not(windows))]
fn vpn_status(dirs: &workstation_helper::vpn::Dirs) -> Result<workstation_helper::vpn::Status, String> {
    workstation_helper::vpn::read_state(dirs).map(|s| s.unwrap_or_else(workstation_helper::vpn::Status::idle)) // fallback: no state file means no run yet, which is idle
}

#[cfg(not(windows))]
fn vpn_start(_: &workstation_helper::vpn::Dirs, _: &str) -> i32 {
    eprintln!("workstation-helper vpn: start runs on Windows only");
    2
}

#[cfg(not(windows))]
fn vpn_view(_: &workstation_helper::vpn::Dirs, _: &str) -> i32 {
    eprintln!("workstation-helper vpn: view runs on Windows only");
    2
}

#[cfg(not(windows))]
fn vpn_run(_: &workstation_helper::vpn::Dirs) -> i32 {
    eprintln!("workstation-helper vpn: run runs on Windows only");
    2
}

#[cfg(windows)]
fn vpn_start(dirs: &workstation_helper::vpn::Dirs, token: &str) -> i32 {
    use workstation_helper::{vpn, winvpn::WinVpn};
    let o = vpn::start(&mut WinVpn::new(), dirs, token);
    println!("{}", o.status.line());
    o.code
}

/// `vpn view --token HEX`: the live view's viewer process. Lines from the run's page go to stdout, lines from stdin go to the run; it keeps
/// nothing. A panic here prints no payload (it could hold what was typed).
#[cfg(windows)]
fn vpn_view(dirs: &workstation_helper::vpn::Dirs, token: &str) -> i32 {
    use workstation_helper::{vpn, winvpn::WinVpn};
    workstation_helper::view::install_panic_hook(true);
    match vpn::view(&mut WinVpn::new(), dirs, token, std::io::BufReader::new(std::io::stdin()), std::io::stdout()) {
        Ok(_) => 0,
        Err((code, e)) => {
            eprintln!("workstation-helper vpn view: {e}");
            code
        }
    }
}

#[cfg(windows)]
fn vpn_run(dirs: &workstation_helper::vpn::Dirs) -> i32 {
    use workstation_helper::{now, vpn, winvpn::WinVpn};
    workstation_helper::view::install_panic_hook(false);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vpn::worker(&mut WinVpn::new(), dirs)));
    match ran {
        Ok(c) => c,
        Err(p) => {
            // while a live view is open the payload is not read: it could hold what was typed
            let why = if workstation_helper::view::VIEW_OPEN.load(std::sync::atomic::Ordering::SeqCst) {
                "details withheld while a live view was open".to_string()
            } else {
                p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown".into()) // fallback: a panic payload that is not text is named unknown
            };
            if let Err(e) = vpn::record_panic(dirs, now(), &why) {
                eprintln!("workstation-helper vpn run: {e}");
            }
            5
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let a = parse(["--port", "9000", "--data", "x"].map(String::from).into_iter()).unwrap().unwrap();
        assert_eq!(a.port, 9000);
        assert!(parse(["--start"].map(String::from).into_iter()).is_err(), "no action from the command line");
        assert!(parse(["--port"].map(String::from).into_iter()).is_err());
    }
}
