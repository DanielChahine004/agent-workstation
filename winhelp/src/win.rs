//! Windows: whether a WSL machine runs (a process snapshot and the registry's list of distributions; `wsl.exe` is never asked),
//! starting the helper's own hidden `wsl.exe`, which programs started `wsl.exe`, sockets no child inherits, and random bytes.
//! Win32 by a few extern declarations: no crates.
use crate::{Linux, Platform};
use std::collections::HashMap;
use std::os::windows::io::AsRawSocket;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

type Handle = isize;
const INVALID_HANDLE: Handle = -1;
const TH32CS_SNAPPROCESS: u32 = 0x2;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
const HANDLE_FLAG_INHERIT: u32 = 0x1;
/// HKEY_CURRENT_USER, sign-extended as Windows defines it.
const HKEY_CURRENT_USER: Handle = 0x8000_0001u32 as i32 as Handle;
const KEY_READ: u32 = 0x2_0019;
const RRF_RT_REG_SZ: u32 = 0x2;
const RRF_RT_REG_DWORD: u32 = 0x10;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_NO_MORE_ITEMS: i32 = 259;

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
    fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    fn GetHandleInformation(h: Handle, flags: *mut u32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(key: Handle, sub: *const u16, options: u32, sam: u32, out: *mut Handle) -> i32;
    fn RegEnumKeyExW(key: Handle, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, class: *mut u16, class_len: *mut u32, written: *mut u64) -> i32;
    fn RegGetValueW(key: Handle, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut core::ffi::c_void, len: *mut u32) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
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

/// Makes a socket non-inheritable, so no program the helper starts (its `wsl.exe`) can hold a connection or the port open
/// (review 4, 3).
pub fn no_inherit(s: &impl AsRawSocket) -> Result<(), String> {
    // SAFETY: a socket of Windows' own provider is a kernel handle, which these calls take; the socket outlives the call
    if unsafe { SetHandleInformation(s.as_raw_socket() as Handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(format!("cannot make a socket non-inheritable: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Whether a socket would be inherited by a program the helper starts.
pub fn inherits(s: &impl AsRawSocket) -> Result<bool, String> {
    let mut f = 0u32;
    // SAFETY: as in `no_inherit`; `f` is a writable u32
    if unsafe { GetHandleInformation(s.as_raw_socket() as Handle, &mut f) } == 0 {
        return Err(format!("cannot read a socket's handle flags: {}", std::io::Error::last_os_error()));
    }
    Ok(f & HANDLE_FLAG_INHERIT != 0)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The registry key that lists WSL's distributions, under HKEY_CURRENT_USER. `WORKSTATION_HELPER_LXSS` names another key, for tests
/// only (tests/install_ps1.rs), so they need no real distribution.
fn lxss_key() -> String {
    std::env::var("WORKSTATION_HELPER_LXSS").unwrap_or_else(|_| r"Software\Microsoft\Windows\CurrentVersion\Lxss".into()) // fallback: the variable is for tests; without it, WSL's own key
}

/// WSL's registered distributions of this Windows user (another user's are not seen), each with its registry `Flags` (`None` if
/// they cannot be read; `crate::VM_MODE` in them is WSL 2). Only subkeys named `{...}` are distributions. A missing key is no
/// distribution.
pub fn distributions() -> Result<Vec<(String, Option<u32>)>, String> {
    let path = lxss_key();
    let mut key: Handle = 0;
    // SAFETY: plain registry calls on buffers sized as passed; the key is closed below
    unsafe {
        match RegOpenKeyExW(HKEY_CURRENT_USER, wide(&path).as_ptr(), 0, KEY_READ, &mut key) {
            0 => {}
            ERROR_FILE_NOT_FOUND => return Ok(Vec::new()),
            rc => return Err(format!(r"cannot open HKCU\{path} (Windows error {rc})")),
        }
        let mut out = Vec::new();
        let mut err = None;
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            match RegEnumKeyExW(key, i, name.as_mut_ptr(), &mut len, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) {
                0 => {}
                ERROR_NO_MORE_ITEMS => break,
                rc => {
                    err = Some(format!(r"cannot list HKCU\{path} (Windows error {rc})"));
                    break;
                }
            }
            let sub = String::from_utf16_lossy(&name[..len as usize]);
            if !sub.starts_with('{') {
                continue;
            }
            let wsub = wide(&sub);
            let mut buf = [0u16; 512];
            let mut blen = (buf.len() * 2) as u32;
            let dname = match RegGetValueW(key, wsub.as_ptr(), wide("DistributionName").as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut blen) {
                0 => String::from_utf16_lossy(&buf[..(blen as usize / 2).saturating_sub(1)]),
                _ => sub.clone(), // fallback: a distribution whose name cannot be read is named by its key
            };
            let mut v = 0u32;
            let mut vlen = 4u32;
            let flags = match RegGetValueW(key, wsub.as_ptr(), wide("Flags").as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut v as *mut u32).cast(), &mut vlen) {
                0 => Some(v),
                _ => None,
            };
            out.push((dname, flags));
        }
        RegCloseKey(key);
        match err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }
}

/// Whether the helper may ever hold the port here: every distribution is WSL 2 (`crate::all_wsl2`). The install asks this through
/// `workstation-helper --wsl-check`.
pub fn wsl2_check() -> Result<(), String> {
    crate::all_wsl2(&distributions()?)
}

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    /// The program's file name without ".exe".
    pub name: String,
}

/// Every running process. A list that stops for any reason but its end is an error (review 4, 1), which counts as up.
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
        // read before any other call can change it
        let end = std::io::Error::last_os_error().raw_os_error();
        CloseHandle(snap);
        crate::list_complete(end)?;
        if out.is_empty() {
            return Err("the process snapshot is empty".into());
        }
        Ok(out)
    }
}

/// How far back a `wsl.exe` counts as the one that started Linux.
const STARTER_WINDOW: Duration = Duration::from_secs(15);

pub struct Windows {
    /// The `wsl.exe` processes this helper started on Start requests and that have not ended. Never the sign-in keeper, which the
    /// helper does not touch, and never ended by the helper.
    own: Vec<std::process::Child>,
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
        Windows { own: Vec::new(), seen: HashMap::new() }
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
        let own: Vec<u32> = self.own.iter().map(|c| c.id()).collect();
        // the helper's own wsl.exe (started on a request) is not a starter
        for p in ps.iter().filter(|p| p.name.eq_ignore_ascii_case("wsl") && p.ppid != me && !own.contains(&p.pid)) {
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
        let l = crate::linux_from_processes(ps.iter().map(|p| p.name.as_str()));
        if l == Linux::Down {
            // review 4, 8: a WSL 1 distribution runs with no machine process, so "no machine" proves nothing unless all are WSL 2
            wsl2_check()?;
        }
        Ok(l)
    }

    fn start_linux(&mut self) -> Result<Option<String>, String> {
        // review 4, 4: a wsl.exe of the helper's still running while Linux is down (a Start is acted on only then) did not bring
        // Linux up. The helper ends no wsl.exe: it starts a new one beside it, and the record says so.
        self.own.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_))));
        let hung: Vec<String> = self.own.iter().map(|c| c.id().to_string()).collect();
        let wsl = Self::wsl()?;
        let child = std::process::Command::new(&wsl)
            .args(["--exec", "sleep", "infinity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", wsl.display()))?;
        self.own.push(child);
        Ok((!hung.is_empty()).then(|| format!("an earlier wsl.exe of the helper's (process {}) is still running and Linux is not up; a new one was started beside it", hung.join(", "))))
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

#[cfg(test)]
mod tests {
    /// The real snapshot ends complete on this PC, and the registry list reads (any result but a failure).
    #[test]
    fn the_process_list_ends_complete() {
        let ps = super::processes().expect("a complete list");
        assert!(ps.iter().any(|p| p.pid == std::process::id()), "this test's own process is in the list");
        super::distributions().expect("the distributions key reads");
    }
}
