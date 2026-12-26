//! install.ps1's Windows helper part, run from the file itself: the Startup line (review A2, B1), the order of the install's last steps
//! (B2), a re-run whose download fails (B3), and replacing a running helper (B5). Tests that run PowerShell or cmd are Windows only.

use std::path::{Path, PathBuf};

fn install_ps1() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("install.ps1")
}

/// Review B2: the Startup entry is written before the install can stop for want of a dashboard address.
#[test]
fn the_startup_entry_comes_before_the_address_check() {
    let t = std::fs::read_to_string(install_ps1()).unwrap();
    let body = &t[t.find("$printed = New-Object").expect("the main body")..];
    let set = body.find("Set-Startup (Get-StartupArgs $port)").expect("the Startup entry is written");
    let check = body.find("if (-not $url)").expect("the address check");
    assert!(set < check, "the Startup entry must come first");
    assert!(body.contains("$port = $defaultPort") && t.contains("$defaultPort = 8765"), "the port defaults to 8765");
}

#[cfg(windows)]
mod windows {
    use super::install_ps1;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const HELPER: &str = env!("CARGO_BIN_EXE_workstation-helper");

    /// A fresh folder for one test, with a profile folder whose name has a space (review B1).
    fn fresh(name: &str) -> (PathBuf, PathBuf) {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap();
        }
        let local = root.join("local app data");
        std::fs::create_dir_all(&local).unwrap();
        (root, local)
    }

    /// PowerShell with install.ps1's functions and `$keepArgs` defined from the file itself, then `script`.
    fn ps(vars: &str, script: &str) -> Output {
        let prelude = format!(
            "$ErrorActionPreference = 'Stop'\n\
             $ast = [Management.Automation.Language.Parser]::ParseFile('{}', [ref]$null, [ref]$null)\n\
             foreach ($d in $ast.FindAll({{ param($a) $a -is [Management.Automation.Language.FunctionDefinitionAst] }}, $false)) {{ . ([scriptblock]::Create($d.Extent.Text)) }}\n\
             foreach ($a in $ast.FindAll({{ param($a) $a -is [Management.Automation.Language.AssignmentStatementAst] -and $a.Left.Extent.Text -eq '$keepArgs' }}, $false)) {{ . ([scriptblock]::Create($a.Extent.Text)) }}\n",
            install_ps1().display()
        );
        let mut c = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(format!("{prelude}{vars}\n{script}\n").as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }

    fn out(o: &Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
    }

    fn helper_args(port: u16) -> String {
        let o = ps("", &format!("Get-HelperArgs {port}"));
        assert!(o.status.success(), "{}", out(&o));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    }

    /// Starts the Startup line (without conhost) with LOCALAPPDATA set to `local`; the old keeper is replaced by writing a marker.
    fn start_line(root: &Path, local: &Path, stdin: Stdio) -> (Child, PathBuf) {
        let marker = root.join("fallback.txt");
        assert!(!marker.display().to_string().contains(' '), "the marker path is used unquoted");
        let args = helper_args(8765);
        let cmd = args.strip_prefix("--headless cmd.exe ").expect("the line runs cmd.exe under conhost");
        assert_eq!(cmd.matches("wsl.exe --exec sleep infinity").count(), 1);
        let cmd = cmd.replace("wsl.exe --exec sleep infinity", &format!("echo fallback> {}", marker.display()));
        let c = Command::new("cmd.exe").raw_arg(cmd).env("LOCALAPPDATA", local).current_dir(root).stdin(stdin).spawn().unwrap();
        (c, marker)
    }

    fn wait(c: &mut Child, within: Duration) -> bool {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if c.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Runs the line to its end; whether it started the old keeper.
    fn keeper_started(root: &Path, local: &Path) -> bool {
        let (mut c, marker) = start_line(root, local, Stdio::null());
        assert!(wait(&mut c, Duration::from_secs(30)), "the line ends");
        marker.exists()
    }

    fn app(local: &Path) -> PathBuf {
        let d = local.join("agent-workstation");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_missing_folder_runs_the_old_keeper() {
        let (root, local) = fresh("line_no_folder");
        assert!(keeper_started(&root, &local));
    }

    #[test]
    fn a_missing_program_runs_the_old_keeper() {
        let (root, local) = fresh("line_no_program");
        app(&local);
        assert!(keeper_started(&root, &local));
    }

    #[test]
    fn a_file_that_is_not_a_program_runs_the_old_keeper() {
        let (root, local) = fresh("line_not_a_program");
        std::fs::write(app(&local).join("workstation-helper.exe"), "not a program").unwrap();
        assert!(keeper_started(&root, &local));
    }

    /// Execution denied (as a block by policy does): cmd gives 5.
    #[test]
    fn a_blocked_program_runs_the_old_keeper() {
        let (root, local) = fresh("line_blocked");
        let exe = app(&local).join("workstation-helper.exe");
        std::fs::copy(HELPER, &exe).unwrap();
        let user = std::env::var("USERNAME").unwrap();
        let st = Command::new("icacls").arg(&exe).args(["/deny", &format!("{user}:(X)")]).stdout(Stdio::null()).status().unwrap();
        assert!(st.success());
        let started = keeper_started(&root, &local);
        Command::new("icacls").arg(&exe).args(["/remove:d", &user]).stdout(Stdio::null()).status().unwrap();
        assert!(started);
    }

    /// Exit 0: another helper runs (its lock is held here).
    #[test]
    fn a_second_helper_starts_nothing() {
        let (root, local) = fresh("line_second");
        let dir = app(&local);
        std::fs::copy(HELPER, dir.join("workstation-helper.exe")).unwrap();
        std::fs::create_dir_all(dir.join("helper")).unwrap();
        use std::os::windows::fs::OpenOptionsExt as _;
        let _lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).share_mode(0).open(dir.join("helper").join("helper.lock")).unwrap();
        assert!(!keeper_started(&root, &local));
    }

    /// Exit 3: the helper cannot set up (its data folder is a file).
    #[test]
    fn a_helper_that_cannot_set_up_starts_nothing() {
        let (root, local) = fresh("line_exit3");
        let dir = app(&local);
        std::fs::copy(HELPER, dir.join("workstation-helper.exe")).unwrap();
        std::fs::write(dir.join("helper"), "a file, not a folder").unwrap();
        let o = Command::new(dir.join("workstation-helper.exe")).env("LOCALAPPDATA", &local).status().unwrap();
        assert_eq!(o.code(), Some(3));
        assert!(!keeper_started(&root, &local));
    }

    /// A helper killed while it runs (here a stand-in that waits on its input, killed as Task Manager kills: exit 1).
    #[test]
    fn a_killed_helper_starts_nothing() {
        let (root, local) = fresh("line_killed");
        let exe = app(&local).join("workstation-helper.exe");
        std::fs::copy(Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("cmd.exe"), &exe).unwrap();
        let (mut c, marker) = start_line(&root, &local, Stdio::piped());
        let pid = find_pid(&exe).expect("the stand-in runs");
        let st = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).stdout(Stdio::null()).status().unwrap();
        assert!(st.success());
        assert!(wait(&mut c, Duration::from_secs(30)));
        assert!(!marker.exists());
    }

    /// The pid of the process running `exe`, polled for up to 10 s.
    fn find_pid(exe: &Path) -> Option<u32> {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            let o = ps("", &format!("@(Get-CimInstance Win32_Process -Filter \"Name='workstation-helper.exe'\" | Where-Object {{ $_.ExecutablePath -eq '{}' }})[0].ProcessId", exe.display()));
            if let Ok(p) = String::from_utf8_lossy(&o.stdout).trim().parse() {
                return Some(p);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        None
    }

    /// The variables install.ps1's functions read, pointing into `local`; a registry key of this test's own.
    fn vars(local: &Path, base: &str, key: &str) -> String {
        let dir = local.join("agent-workstation");
        format!(
            "$base = '{base}'\n$helperDir = '{}'\n$helperExe = '{}'\n$uninstallKey = 'HKCU:\\Software\\{key}'\n",
            dir.display(),
            dir.join("workstation-helper.exe").display()
        )
    }

    /// Review B3: a re-run whose download fails leaves the installed helper, and keeps the helper's Startup line.
    #[test]
    fn a_failed_download_keeps_the_installed_helper() {
        let (_root, local) = fresh("install_keep");
        let exe = app(&local).join("workstation-helper.exe");
        std::fs::copy(HELPER, &exe).unwrap();
        let before = std::fs::read(&exe).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port(); // closed again: the download is refused
        let o = ps(&vars(&local, &format!("http://127.0.0.1:{port}"), "AgentWorkstationHelperTestKeep"), "$a = Get-StartupArgs 8765; \"ARGS=$a\"");
        let text = out(&o);
        assert!(o.status.success(), "{text}");
        assert!(text.contains(&format!("ARGS={}", helper_args(8765))), "{text}");
        assert!(text.contains("the one already installed stays"), "{text}");
        assert_eq!(std::fs::read(&exe).unwrap(), before);
        let left: Vec<_> = std::fs::read_dir(exe.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["workstation-helper.exe"], "no partial download is left");
    }

    #[test]
    fn without_a_helper_a_failed_download_gives_the_old_keeper() {
        let (_root, local) = fresh("install_none");
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let o = ps(&vars(&local, &format!("http://127.0.0.1:{port}"), "AgentWorkstationHelperTestNone"), "$a = Get-StartupArgs 8765; \"ARGS=$a\"");
        let text = out(&o);
        assert!(text.contains("ARGS=--headless wsl.exe --exec sleep infinity"), "{text}");
    }

    /// Serves `files` (path, bytes) over HTTP on a free port until the test ends.
    fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                match files.iter().find(|(p, _)| *p == path) {
                    Some((_, b)) => {
                        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes());
                        let _ = s.write_all(b);
                    }
                    None => {
                        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
        });
        base
    }

    fn sha256_hex(path: &Path) -> String {
        let o = ps("", &format!("(Get-FileHash -Algorithm SHA256 '{}').Hash.ToLower()", path.display()));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    }

    /// Review B5: an install over a running helper stops it, waits for it to exit, and replaces the file.
    #[test]
    fn an_install_replaces_a_running_helper() {
        let (root, local) = fresh("install_running");
        let exe = app(&local).join("workstation-helper.exe");
        // the running "helper": a copy of ping that runs for a minute, holding its file open as a running program does
        std::fs::copy(Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("PING.EXE"), &exe).unwrap();
        let mut running = Command::new(&exe).args(["-n", "60", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap();
        let fresh_bin = root.join("new.exe");
        std::fs::copy(HELPER, &fresh_bin).unwrap();
        let sum = sha256_hex(&fresh_bin);
        let base = serve(vec![("/workstation-helper.exe", std::fs::read(&fresh_bin).unwrap()), ("/workstation-helper.exe.sha256", format!("{sum}  workstation-helper.exe\n").into_bytes())]);
        let key = "AgentWorkstationHelperTestRunning";
        let o = ps(&vars(&local, &base, key), &format!("Install-Helper; 'INSTALLED'; Remove-Item -Force 'HKCU:\\Software\\{key}'"));
        let text = out(&o);
        assert!(o.status.success() && text.contains("INSTALLED"), "{text}");
        assert!(wait(&mut running, Duration::from_secs(5)), "the running helper was stopped");
        assert_eq!(sha256_hex(&exe), sum, "the new helper is in place");
        assert!(exe.with_file_name("uninstall-helper.ps1").exists());
    }

    /// Review B1 at the source: the line holds no quotes inside its command, so a space in the profile folder cannot split it.
    #[test]
    fn the_line_holds_no_user_folder_and_no_inner_quotes() {
        let a = helper_args(8765);
        let inner = a.split_once("/c \"").unwrap().1.strip_suffix('"').unwrap();
        assert!(!inner.contains('"'), "{inner}");
        assert!(inner.contains("cd /d %LOCALAPPDATA%\\agent-workstation") && inner.contains("--port 8765"));
        let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap();
        assert!(readme.contains(&format!("conhost.exe {a}\n")), "README shows the line install.ps1 writes");
    }
}
