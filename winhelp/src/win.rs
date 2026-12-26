//! Windows: whether the dashboard's distribution runs (a process snapshot first: with no WSL machine, `wsl.exe` is never called; with
//! one, `wsl.exe --list --running`), starting the helper's own hidden `wsl.exe`, which programs started `wsl.exe`, and random bytes.
//! Win32 by a few extern declarations: no crates.
use crate::{Linux, Platform};
use std::collections::HashMap;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

type Handle = isize;
const INVALID_HANDLE: Handle = -1;
const TH32CS_SNAPPROCESS: u32 = 0x2;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snap: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snap: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn CloseHandle(h: Handle) -> i32;
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(alg: *mut core::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
}

pub fn random16() -> Result<[u8; 16], String> {
    let mut b = [0u8; 16];
    // SAFETY: the buffer is 16 writable bytes; a null algorithm handle with this flag asks for the system's generator
    let st = unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if st != 0 {
        return Err(format!("BCryptGenRandom failed with status {st:#x}"));
    }
    Ok(b)
}

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// The program's file name without ".exe".
    pub name: String,
}

pub fn processes() -> Result<Vec<Proc>, String> {
    // SAFETY: plain Win32 calls; the entry is sized by dw_size as the API requires and the handle is closed below
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE {
            return Err(format!("CreateToolhelp32Snapshot failed: {}", std::io::Error::last_os_error()));
        }
        let mut e: ProcessEntry32W = std::mem::zeroed();
        e.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut out = Vec::new();
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let n = e.sz_exe_file.iter().position(|&c| c == 0).expect("Windows ends a process name with a NUL");
            let name = String::from_utf16_lossy(&e.sz_exe_file[..n]);
            let name = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).map(str::to_string).unwrap_or(name.clone()); // fallback: a name with no .exe ending is kept whole
            out.push(Proc { pid: e.th32_process_id, ppid: e.th32_parent_process_id, name });
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
        if out.is_empty() {
            return Err("the process snapshot is empty".into());
        }
        Ok(out)
    }
}

/// How far back a `wsl.exe` counts as the one that started Linux.
const STARTER_WINDOW: Duration = Duration::from_secs(15);
/// While the machine runs, `wsl.exe --list --running` is asked at most this often.
const LIST_EVERY: Duration = Duration::from_secs(3);
/// `wsl.exe --list --running` must answer within this time.
const LIST_WITHIN: Duration = Duration::from_secs(10);

pub struct Windows {
    /// The dashboard's distribution (`--distro`); `None`: any distribution counts.
    distro: Option<String>,
    /// The `wsl.exe` this helper started on a Start request. Never the sign-in keeper, which the helper does not touch.
    own: Option<std::process::Child>,
    /// The last answer of `wsl.exe --list --running`, and when.
    listed: Option<(Instant, Linux)>,
    /// `wsl.exe` processes seen, by process id: when first seen and who started them.
    seen: HashMap<u32, (Instant, String)>,
}

impl Windows {
    pub fn new(distro: Option<String>) -> Windows {
        Windows { distro, own: None, listed: None, seen: HashMap::new() }
    }

    fn wsl() -> Result<PathBuf, String> {
        let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
        Ok(PathBuf::from(root).join("System32").join("wsl.exe"))
    }

    /// `wsl.exe --list --running --quiet`, called only while a WSL machine may run (so it starts nothing).
    fn list_running(&self) -> Result<Linux, String> {
        let wsl = Self::wsl()?;
        let mut c = std::process::Command::new(&wsl)
            .args(["--list", "--running", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot run {} --list --running: {e}", wsl.display()))?;
        let end = Instant::now() + LIST_WITHIN;
        loop {
            match c.try_wait().map_err(|e| format!("waiting for wsl.exe --list --running: {e}"))? {
                Some(_) => break,
                None if Instant::now() >= end => {
                    // fallback: a hung query is ended and reported; it is the helper's own child, nothing else
                    let _ = c.kill();
                    return Err(format!("wsl.exe --list --running gave no answer within {} s", LIST_WITHIN.as_secs()));
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let mut out = Vec::new();
        use std::io::Read as _;
        c.stdout.take().expect("stdout was piped").read_to_end(&mut out).map_err(|e| format!("reading wsl.exe --list --running: {e}"))?;
        Ok(if crate::distro_running(&out, self.distro.as_deref())? { Linux::Up } else { Linux::Down })
    }
}

fn name_of(ps: &[Proc], pid: u32) -> Option<&str> {
    ps.iter().find(|p| p.pid == pid).map(|p| p.name.as_str())
}

impl Platform for Windows {
    fn linux(&mut self) -> Result<Linux, String> {
        let ps = processes()?;
        let now = Instant::now();
        let me = std::process::id();
        let own = self.own.as_ref().map(|c| c.id());
        // the helper's own wsl.exe processes (its keeper, its list queries) are not starters
        for p in ps.iter().filter(|p| p.name.eq_ignore_ascii_case("wsl") && p.ppid != me && Some(p.pid) != own) {
            self.seen.entry(p.pid).or_insert_with(|| {
                let chain = match name_of(&ps, p.ppid) {
                    Some(parent) => match ps.iter().find(|q| q.pid == p.ppid).and_then(|q| name_of(&ps, q.ppid)) {
                        Some(grand) => format!("{grand}.exe > {parent}.exe"),
                        None => format!("{parent}.exe"),
                    },
                    None => "a program that has already exited".to_string(),
                };
                (now, chain)
            });
        }
        let alive: Vec<u32> = ps.iter().map(|p| p.pid).collect();
        self.seen.retain(|pid, (first, _)| alive.contains(pid) || now.duration_since(*first) < STARTER_WINDOW);
        if !crate::vm_may_run(ps.iter().map(|p| p.name.as_str())) {
            self.listed = None;
            return Ok(Linux::Down);
        }
        match self.listed {
            Some((at, l)) if now.duration_since(at) < LIST_EVERY => Ok(l),
            _ => {
                let l = self.list_running()?;
                self.listed = Some((now, l));
                Ok(l)
            }
        }
    }

    fn start_linux(&mut self) -> Result<(), String> {
        if let Some(c) = &mut self.own {
            if c.try_wait().map_err(|e| format!("checking the helper's own wsl.exe: {e}"))?.is_none() {
                return Ok(()); // still running: it is starting Linux already
            }
        }
        let wsl = Self::wsl()?;
        let mut cmd = std::process::Command::new(&wsl);
        if let Some(d) = &self.distro {
            cmd.args(["-d", d]);
        }
        let child = cmd
            .args(["--exec", "sleep", "infinity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", wsl.display()))?;
        self.own = Some(child);
        self.listed = None;
        Ok(())
    }

    fn recent_starters(&mut self) -> Vec<String> {
        let now = Instant::now();
        let mut out: Vec<String> = Vec::new();
        for (first, chain) in self.seen.values() {
            if now.duration_since(*first) < STARTER_WINDOW && !out.contains(chain) {
                out.push(chain.clone());
            }
        }
        out
    }
}
