//! install.ps1's Windows helper part, read and run from the file itself. Review 2's design: the shortcut that keeps WSL running is
//! master's, unchanged, and the helper part never touches it; a download that does not run never replaces a working helper (R4); the
//! install says truthfully whether the helper runs (R2); the uninstaller removes the helper's things only. Tests that run PowerShell are
//! Windows only and work in a scratch folder, a scratch Startup folder, a scratch registry key and spare ports.

use std::path::Path;

fn install_ps1() -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("install.ps1");
    std::fs::read_to_string(p).unwrap().replace("\r\n", "\n") // a Windows checkout may give CRLF (review 2, R1)
}

/// master's lines that keep WSL running from each sign-in, which this branch must leave exactly as they are.
const KEEPER: [&str; 2] = [
    "# WSL stops a distribution once no Windows program is attached to it, which would stop the dashboard with it; a hidden
# `sleep infinity` started now and at each sign-in (a shortcut in the Startup folder) keeps it running
$keep = Join-Path ([Environment]::GetFolderPath('Startup')) 'Agent workstation (keeps WSL running).lnk'
$conhost = Join-Path $env:SystemRoot 'System32\\conhost.exe'
$keepArgs = '--headless wsl.exe --exec sleep infinity'
",
    "$ws = New-Object -ComObject WScript.Shell
$lnk = $ws.CreateShortcut($keep)
$lnk.TargetPath = $conhost
$lnk.Arguments = $keepArgs
$lnk.Description = 'Keeps WSL running while you are signed in, so the workstation dashboard stays up.'
$lnk.Save()
$running = @(Get-CimInstance Win32_Process -Filter \"Name='wsl.exe'\" | Where-Object { $_.CommandLine -like '*--exec sleep infinity*' })
if ($running.Count -eq 0) { Start-Process -FilePath $conhost -ArgumentList $keepArgs -WindowStyle Hidden }
Write-Host \"WSL keeps running while you are signed in (remove the shortcut '$keep' to stop that).\"
",
];

fn helper_part(t: &str) -> &str {
    let a = t.find("# ---- The Windows helper (winhelp/) ----").expect("the helper part's start marker");
    let b = t.find("# ---- end of the Windows helper ----").expect("the helper part's end marker");
    &t[a..b]
}

/// Review 2: the keeper is master's, unchanged, and is written before the helper part runs.
#[test]
fn the_keeper_is_masters_and_comes_first() {
    let t = install_ps1();
    for k in KEEPER {
        assert_eq!(t.matches(k).count(), 1, "master's keeper lines, unchanged:\n{k}");
    }
    let body = &t[t.find("$printed = New-Object").expect("the main body")..];
    let kept = body.find("WSL keeps running while you are signed in").unwrap();
    let helper = body.find("Install-WindowsHelper $port\n").expect("the helper part is called");
    let check = body.find("if (-not $url)").expect("the address check");
    assert!(kept < helper && helper < check, "keeper, then the helper (review B2: before the address check)");
}

/// Review 2: nothing in the helper part (its uninstaller included) names the keeper, stops WSL, or starts Linux.
#[test]
fn the_helper_part_never_touches_the_keeper_or_wsl() {
    let t = install_ps1();
    let h = helper_part(&t);
    for bad in ["$keep", "$conhost", "keeps WSL running", "sleep infinity", "wsl.exe", "--shutdown", "--terminate"] {
        assert!(!h.contains(bad), "the helper part holds {bad:?}");
    }
}

/// The helper part uses no cmdlet that lives in a script module Windows PowerShell must load: on CI (PowerShell 7 installed beside
/// it) `Get-FileHash` was "not recognized" (run 51930012880). .NET does the hashing instead.
#[test]
fn the_helper_part_needs_no_script_module_cmdlet() {
    let t = install_ps1();
    for bad in ["Get-FileHash", "Expand-Archive", "Compress-Archive"] {
        assert!(!helper_part(&t).contains(bad), "the helper part calls {bad}");
    }
}

/// Review 3, N6: the uninstaller finds the Startup folder when it runs, so the file holds no user folder, and it is written as ASCII.
#[test]
fn the_uninstaller_finds_the_shortcut_when_it_runs() {
    let t = install_ps1();
    let h = helper_part(&t);
    let s = h.find("$text = @'").expect("the uninstaller");
    let un = &h[s..s + h[s..].find("\n'@").expect("its end")];
    assert!(un.contains("param([string]$Startup = [Environment]::GetFolderPath('Startup'))"), "{un}");
    assert!(!un.contains("HELPER_LNK") && !h.contains("$helperLnk.Replace"), "no path is baked in");
    assert!(un.is_ascii() && h.contains("Set-Content -Encoding ascii -Path $un"));
}

#[cfg(windows)]
mod windows {
    use super::install_ps1;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const HELPER: &str = env!("CARGO_BIN_EXE_workstation-helper");

    /// A fresh folder for one test, with a profile folder whose name has a space, and a Startup folder.
    fn fresh(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap();
        }
        let (local, startup) = (root.join("local app data"), root.join("start up"));
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&startup).unwrap();
        (root, local, startup)
    }

    /// PowerShell with install.ps1's functions defined from the file itself, then `script`; a test's WSL list (`vars_wsl`) is
    /// removed at the end. Commands come on stdin, where a block spanning lines runs only after a blank line.
    fn ps(vars: &str, script: &str) -> Output {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("install.ps1");
        let prelude = format!(
            "$ErrorActionPreference = 'Stop'\n\
             $ast = [Management.Automation.Language.Parser]::ParseFile('{}', [ref]$null, [ref]$null)\n\
             foreach ($d in $ast.FindAll({{ param($a) $a -is [Management.Automation.Language.FunctionDefinitionAst] }}, $false)) {{ . ([scriptblock]::Create($d.Extent.Text)) }}\n",
            file.display()
        );
        let mut c = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let script = format!("try {{\n{script}\n}} finally {{ if ($lxssTest) {{ Remove-Item -Recurse -Force \"HKCU:\\$lxssTest\" -ErrorAction SilentlyContinue }} }}");
        c.stdin.take().unwrap().write_all(format!("{prelude}$lxssTest = $null\n{vars}\n{script}\n\n").as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }

    fn out(o: &Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
    }

    /// The variables the helper part reads, all in scratch: its folder, a Startup folder, a registry key of the test's own, and
    /// LOCALAPPDATA (so a helper started here keeps its data in scratch); WSL's list of distributions is one of the test's own, with
    /// one WSL 2 distribution.
    fn vars(local: &Path, startup: &Path, base: &str, key: &str) -> String {
        vars_wsl(local, startup, base, key, 2)
    }

    /// As `vars`, with the test's one distribution on WSL `version` (the helper reads that list through WORKSTATION_HELPER_LXSS). As
    /// WSL writes it (review 5, 1): `Version` 2 (the file system) either way, and `Flags` 0xf for WSL 2, 0x7 for WSL 1.
    fn vars_wsl(local: &Path, startup: &Path, base: &str, key: &str, version: u32) -> String {
        let flags = if version == 2 { 0xf } else { 0x7 };
        let dir = local.join("agent-workstation");
        format!(
            "$base = '{base}'\n$helperDir = '{}'\n$helperExe = '{}'\n$helperLnk = '{}'\n$uninstallKey = 'HKCU:\\Software\\{key}'\n$env:LOCALAPPDATA = '{}'\n\
             $lxssTest = 'Software\\{key}Lxss'\n$env:WORKSTATION_HELPER_LXSS = $lxssTest\n\
             $d = New-Item -Force \"HKCU:\\$lxssTest\\{{00000000-0000-0000-0000-000000000001}}\"\n\
             New-ItemProperty -Force -Path $d.PSPath -Name DistributionName -Value 'TestLinux' | Out-Null\n\
             New-ItemProperty -Force -Path $d.PSPath -Name Version -PropertyType DWord -Value 2 | Out-Null\n\
             New-ItemProperty -Force -Path $d.PSPath -Name Flags -PropertyType DWord -Value {flags} | Out-Null\n",
            dir.display(),
            dir.join("workstation-helper.exe").display(),
            startup.join("Agent workstation (Windows helper).lnk").display(),
            local.display()
        )
    }

    fn app(local: &Path) -> PathBuf {
        let d = local.join("agent-workstation");
        std::fs::create_dir_all(&d).unwrap();
        d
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

    /// A port nothing listens on.
    fn spare_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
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

    /// A release folder serving `program` with its true checksum.
    fn release(program: Vec<u8>) -> String {
        let sum = crate::sha256_hex(&program);
        serve(vec![("/workstation-helper.exe", program), ("/workstation-helper.exe.sha256", format!("{sum}  workstation-helper.exe\n").into_bytes())])
    }

    /// A stand-in for a running helper at `exe`: a copy of ping that runs for a minute, holding its file open as a running program does.
    fn running_stand_in(exe: &Path) -> Child {
        std::fs::copy(Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("PING.EXE"), exe).unwrap();
        Command::new(exe).args(["-n", "60", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// Review B5: an install over a running helper stops it, waits for it to exit, and replaces the file.
    #[test]
    fn an_install_replaces_a_running_helper() {
        let (_root, local, startup) = fresh("install_running");
        let exe = app(&local).join("workstation-helper.exe");
        let mut running = running_stand_in(&exe);
        let new = std::fs::read(HELPER).unwrap();
        let o = ps(&vars(&local, &startup, &release(new.clone()), "AgentWorkstationHelperTestRunning"), "$v = Install-HelperFile; \"VERSION=$v\"");
        let text = out(&o);
        assert!(o.status.success() && text.contains(&format!("VERSION={}", env!("CARGO_PKG_VERSION"))), "{text}");
        assert!(wait(&mut running, Duration::from_secs(5)), "the running helper was stopped");
        assert_eq!(std::fs::read(&exe).unwrap(), new, "the new helper is in place");
        assert_eq!(names(exe.parent().unwrap()), ["workstation-helper.exe"], "no download is left beside it");
    }

    /// Review 2, R4: a download with a good checksum that is not a working helper leaves the installed one running and unchanged.
    #[test]
    fn a_download_that_does_not_run_leaves_the_installed_helper() {
        let (_root, local, startup) = fresh("install_not_a_program");
        let exe = app(&local).join("workstation-helper.exe");
        let mut running = running_stand_in(&exe);
        let before = std::fs::read(&exe).unwrap();
        let o = ps(&vars(&local, &startup, &release(b"not a program".to_vec()), "AgentWorkstationHelperTestBad"), "Install-HelperFile");
        let text = out(&o);
        assert!(!o.status.success() && text.contains("does not run"), "{text}");
        assert!(running.try_wait().unwrap().is_none(), "the installed helper still runs");
        assert_eq!(std::fs::read(&exe).unwrap(), before);
        assert_eq!(names(exe.parent().unwrap()), ["workstation-helper.exe"]);
        running.kill().unwrap();
    }

    /// With no helper and a failed download, nothing is installed and the install says so (the keeper works as before).
    #[test]
    fn without_a_helper_a_failed_download_installs_nothing() {
        let (_root, local, startup) = fresh("install_none");
        let key = "AgentWorkstationHelperTestNone";
        let o = ps(&vars(&local, &startup, &format!("http://127.0.0.1:{}", spare_port()), key), &format!("Install-WindowsHelper {}; \"KEY=$(Test-Path 'HKCU:\\Software\\{key}')\"", spare_port()));
        let text = out(&o);
        assert!(o.status.success() && text.contains("WSL keeps running as before, without the Start Linux page") && text.contains("KEY=False"), "{text}");
        assert!(names(&startup).is_empty(), "no shortcut is written");
    }

    /// Review 2, R2: the install says so when the helper it started does not keep running (here it cannot set up: exit 3).
    #[test]
    fn the_install_says_when_the_helper_does_not_run() {
        let (_root, local, startup) = fresh("install_exits");
        let dir = app(&local);
        std::fs::write(dir.join("helper"), "a file, not a folder").unwrap();
        let key = "AgentWorkstationHelperTestExits";
        let o = ps(&vars(&local, &startup, &release(std::fs::read(HELPER).unwrap()), key), &format!("Install-WindowsHelper {}; Remove-Item -Force 'HKCU:\\Software\\{key}'", spare_port()));
        let text = out(&o);
        assert!(o.status.success() && text.contains("was installed but is not running (it ended at once with exit 3"), "{text}");
    }

    /// Review B3 and review 2: a re-run whose download fails keeps the installed helper, starts it from its own shortcut, and the
    /// uninstaller then removes the helper's things and leaves the keeper's shortcut.
    #[test]
    fn a_failed_download_keeps_the_helper_and_uninstall_leaves_the_keeper() {
        let (_root, local, startup) = fresh("install_keep");
        let exe = app(&local).join("workstation-helper.exe");
        std::fs::copy(HELPER, &exe).unwrap();
        let before = std::fs::read(&exe).unwrap();
        let keeper = startup.join("Agent workstation (keeps WSL running).lnk");
        std::fs::write(&keeper, "the keeper's shortcut").unwrap();
        let key = "AgentWorkstationHelperTestKeep";
        let port = spare_port();
        let v = vars(&local, &startup, &format!("http://127.0.0.1:{}", spare_port()), key);
        let o = ps(&v, &format!("Install-WindowsHelper {port}"));
        let text = out(&o);
        let un = exe.with_file_name("uninstall-helper.ps1");
        let u = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&un).arg("-Startup").arg(&startup).output();
        assert!(o.status.success() && text.contains("the one already installed is kept and restarted") && text.contains("runs: while Linux is stopped"), "{text}");
        assert_eq!(std::fs::read(&exe).ok(), None, "the uninstaller removed the program ({} bytes before)", before.len());
        let u = u.unwrap();
        assert!(u.status.success(), "{}", out(&u));
        assert_eq!(names(&startup), ["Agent workstation (keeps WSL running).lnk"], "only the helper's shortcut is gone");
        assert_eq!(std::fs::read_to_string(&keeper).unwrap(), "the keeper's shortcut");
        assert!(!local.join("agent-workstation").exists(), "the helper's folder is gone");
        let k = ps("", &format!("Test-Path 'HKCU:\\Software\\{key}'"));
        assert_eq!(String::from_utf8_lossy(&k.stdout).trim(), "False", "its Installed apps entry is gone");
    }

    /// Review 3, N5: an older helper still running must not make a failed start look like a running one. Here the "helper" is a
    /// copy of ping, running, and the new start (ping with --port) ends at once.
    #[test]
    fn a_start_that_ends_is_reported_even_while_an_older_helper_ran() {
        let (_root, local, startup) = fresh("start_old_running");
        let exe = app(&local).join("workstation-helper.exe");
        let mut old = running_stand_in(&exe);
        let o = ps(&vars(&local, &startup, "http://127.0.0.1:1", "AgentWorkstationHelperTestOld"), &format!("$why = Start-Helper {}; \"WHY=$why\"", spare_port()));
        let text = out(&o);
        assert!(o.status.success() && text.contains("WHY=it ended at once with exit"), "{text}");
        assert!(wait(&mut old, Duration::from_secs(5)), "the older one was stopped first");
    }

    /// Review 4, 8: with a WSL 1 distribution the helper cannot tell whether Linux runs: nothing is installed, and a helper already
    /// there is stopped and loses its shortcut (it stays on disk, removable from Installed apps).
    #[test]
    fn a_wsl1_distribution_gets_no_helper() {
        let (_root, local, startup) = fresh("install_wsl1");
        let key = "AgentWorkstationHelperTestWslOne";
        let o = ps(&vars_wsl(&local, &startup, &release(std::fs::read(HELPER).unwrap()), key, 1), &format!("Install-WindowsHelper {}; \"KEY=$(Test-Path 'HKCU:\\Software\\{key}')\"", spare_port()));
        let text = out(&o);
        assert!(o.status.success() && text.contains("was not installed") && text.contains("TestLinux is WSL 1") && text.contains("KEY=False"), "{text}");
        assert!(names(&startup).is_empty(), "no shortcut");
        assert!(!local.join("agent-workstation").join("workstation-helper.exe").exists(), "no program");
        let exe = app(&local).join("workstation-helper.exe");
        std::fs::copy(HELPER, &exe).unwrap();
        std::fs::write(startup.join("Agent workstation (Windows helper).lnk"), "an earlier shortcut").unwrap();
        let o = ps(&vars_wsl(&local, &startup, &format!("http://127.0.0.1:{}", spare_port()), key, 1), &format!("Install-WindowsHelper {}", spare_port()));
        let text = out(&o);
        assert!(o.status.success() && text.contains("is not started (TestLinux is WSL 1"), "{text}");
        assert!(names(&startup).is_empty(), "the earlier shortcut is gone");
    }

    /// The shortcut the helper part writes runs the helper itself: no cmd line, no keeper.
    #[test]
    fn the_helpers_shortcut_runs_the_helper_only() {
        let t = install_ps1();
        let h = super::helper_part(&t);
        assert!(h.contains("$lnk.TargetPath = $helperExe") && h.contains("$a = \"--port $port\""), "{h}");
        assert!(!h.contains("cmd.exe"));
    }
}

/// SHA-256 (FIPS 180-4), so the tests need no outside program to check a download (review 2, R1: PowerShell's gave nothing on CI).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in m.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[test]
fn sha256_matches_known_values() {
    assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    // 56 bytes: the padding needs a second block
    assert_eq!(sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
}
