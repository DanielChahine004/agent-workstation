//! Windows: whether the Linux virtual machine runs (its `vmmemWSL` process, read from a process snapshot, so `wsl.exe` is never called to
//! ask), starting the hidden `wsl.exe` that keeps Linux running, which programs started `wsl.exe`, and random bytes. Win32 by a few
//! extern declarations: no crates.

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

pub struct Windows {
    data: PathBuf,
    /// The helper's own `wsl.exe` (kept in `keeper.pid`, so an updated helper takes over the running one instead of adding another).
    keeper: Option<u32>,
    /// `wsl.exe` processes seen, by process id: when first seen and who started them.
    seen: HashMap<u32, (Instant, String)>,
}

impl Windows {
    pub fn new(data: PathBuf) -> Result<Windows, String> {
        let f = data.join("keeper.pid");
        let keeper = match std::fs::read_to_string(&f) {
            Ok(t) => Some(t.trim().parse::<u32>().map_err(|e| format!("{} holds {:?}, not a process id: {e}", f.display(), t.trim()))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read {}: {e}", f.display())),
        };
        Ok(Windows { data, keeper, seen: HashMap::new() })
    }

    fn keeper_alive(&self, ps: &[Proc]) -> bool {
        self.keeper.is_some_and(|k| ps.iter().any(|p| p.pid == k && p.name.eq_ignore_ascii_case("wsl")))
    }
}

fn name_of(ps: &[Proc], pid: u32) -> Option<&str> {
    ps.iter().find(|p| p.pid == pid).map(|p| p.name.as_str())
}

impl Platform for Windows {
    fn linux(&mut self) -> Result<Linux, String> {
        let ps = processes()?;
        let now = Instant::now();
        for p in ps.iter().filter(|p| p.name.eq_ignore_ascii_case("wsl")) {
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
        let up = ps.iter().any(|p| p.name.eq_ignore_ascii_case("vmmemWSL"));
        Ok(if up { Linux::Up } else { Linux::Down })
    }

    fn start_linux(&mut self) -> Result<(), String> {
        let ps = processes()?;
        if self.keeper_alive(&ps) {
            return Ok(());
        }
        let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
        let wsl = PathBuf::from(root).join("System32").join("wsl.exe");
        let child = std::process::Command::new(&wsl)
            .args(["--exec", "sleep", "infinity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", wsl.display()))?;
        let pid = child.id();
        self.keeper = Some(pid);
        let f = self.data.join("keeper.pid");
        std::fs::write(&f, pid.to_string()).map_err(|e| format!("Linux is starting, but {} could not be written: {e}", f.display()))
    }

    fn recent_starters(&mut self) -> Vec<String> {
        let now = Instant::now();
        let mut out: Vec<String> = Vec::new();
        for (pid, (first, chain)) in &self.seen {
            if Some(*pid) != self.keeper && now.duration_since(*first) < STARTER_WINDOW && !out.contains(chain) {
                out.push(chain.clone());
            }
        }
        out
    }
}
