//! Windows: whether a WSL machine runs (a process snapshot; `wsl.exe` is never asked), starting the helper's own hidden `wsl.exe`,
//! which programs started `wsl.exe`, and random bytes.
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

pub struct Windows {
    /// The `wsl.exe` this helper started on a Start request. Never the sign-in keeper, which the helper does not touch.
    own: Option<std::process::Child>,
    /// `wsl.exe` processes seen, by process id: when first seen and who started them.
    seen: HashMap<u32, (Instant, String)>,
}

impl Default for Windows {
    fn default() -> Windows {
        Windows::new()
    }
}

impl Windows {
    pub fn new() -> Windows {
        Windows { own: None, seen: HashMap::new() }
    }

    fn wsl() -> Result<PathBuf, String> {
        let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
        Ok(PathBuf::from(root).join("System32").join("wsl.exe"))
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
        // the helper's own wsl.exe (started on a request) is not a starter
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
        Ok(crate::linux_from_processes(ps.iter().map(|p| p.name.as_str())))
    }

    fn start_linux(&mut self) -> Result<(), String> {
        if let Some(c) = &mut self.own {
            if c.try_wait().map_err(|e| format!("checking the helper's own wsl.exe: {e}"))?.is_none() {
                return Ok(()); // still running: it is starting Linux already
            }
        }
        let wsl = Self::wsl()?;
        let child = std::process::Command::new(&wsl)
            .args(["--exec", "sleep", "infinity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", wsl.display()))?;
        self.own = Some(child);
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
