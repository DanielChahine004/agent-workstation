//! Windows side of the VPN reconnect (`vpn.rs`): the run lock (a named mutex), the detached worker, Chrome with its DevTools pipe on fds 3
//! and 4, ShellExecute. Win32 by extern declarations, no crates, as in `win.rs`.
//!
//! Chrome's `--remote-debugging-pipe` reads its commands from C runtime file descriptor 3 and writes its answers to 4. Windows passes
//! descriptors to a child in `STARTUPINFO.lpReserved2` (a count, one flag byte per descriptor, then one handle per descriptor), which
//! `Command` cannot set, so Chrome is started with `CreateProcessW` here.
use crate::cdp::{Cdp, CdpBrowser, ChromeProc};
use crate::policy;
use crate::vpn::{Checked, Config, Found, Mode, Opener, VpnPlatform};
use crate::{Mono, UnixSecs};
use std::os::windows::io::FromRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

type Handle = isize;
const HANDLE_FLAG_INHERIT: u32 = 0x1;
const ERROR_ALREADY_EXISTS: i32 = 183;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED_0: u32 = 0x80;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = 0xFFFF_FFFF;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const STARTF_USESTDHANDLES: u32 = 0x100;
const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
/// C runtime descriptor flags (`FOPEN`, `FPIPE`, `FDEV`).
const FOPEN: u8 = 0x01;
const FPIPE: u8 = 0x08;
const FDEV: u8 = 0x40;
const SW_SHOWNORMAL: i32 = 1;

/// The name of the run lock. `WORKSTATION_HELPER_VPN_MUTEX` names another, for tests only, so a test never meets a real run.
pub const MUTEX_NAME: &str = r"Local\AgentWorkstationVpn";

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut core::ffi::c_void,
    b_inherit_handle: i32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: u32,
    dw_y: u32,
    dw_x_size: u32,
    dw_y_size: u32,
    dw_x_count_chars: u32,
    dw_y_count_chars: u32,
    dw_fill_attribute: u32,
    dw_flags: u32,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: Handle,
    h_std_output: Handle,
    h_std_error: Handle,
}

#[repr(C)]
struct ProcessInformation {
    h_process: Handle,
    h_thread: Handle,
    dw_process_id: u32,
    dw_thread_id: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attrs: *const SecurityAttributes, initial_owner: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn CloseHandle(h: Handle) -> i32;
    fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    fn GetStdHandle(which: u32) -> Handle;
    fn CreatePipe(read: *mut Handle, write: *mut Handle, attrs: *const SecurityAttributes, size: u32) -> i32;
    fn CreateProcessW(app: *const u16, cmd: *mut u16, pa: *const SecurityAttributes, ta: *const SecurityAttributes, inherit: i32, flags: u32, env: *const core::ffi::c_void, cwd: *const u16, si: *mut StartupInfoW, pi: *mut ProcessInformation) -> i32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
}

#[link(name = "wtsapi32")]
extern "system" {
    fn WTSQuerySessionInformationW(server: Handle, session: u32, class: i32, buf: *mut *mut u8, bytes: *mut u32) -> i32;
    fn WTSFreeMemory(p: *mut core::ffi::c_void);
}

/// `WTSInfoExW`: a `WTSINFOEXW` (level 1: session id, connect state, lock flag at offsets 8, 12 and 16 of the 8-aligned union).
const WTS_SESSION_INFO_EX: i32 = 25;

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(key: Handle, sub: *const u16, options: u32, sam: u32, out: *mut Handle) -> i32;
    fn RegQueryValueExW(key: Handle, name: *const u16, reserved: *mut u32, kind: *mut u32, data: *mut u8, len: *mut u32) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
    fn RegEnumValueW(key: Handle, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, kind: *mut u32, data: *mut u8, data_len: *mut u32) -> i32;
}

/// HKEY_CLASSES_ROOT, sign-extended as Windows defines it.
const HKEY_CLASSES_ROOT: Handle = 0x8000_0000u32 as i32 as Handle;
const HKEY_CURRENT_USER: Handle = 0x8000_0001u32 as i32 as Handle;
const HKEY_LOCAL_MACHINE: Handle = 0x8000_0002u32 as i32 as Handle;
const ERROR_NO_MORE_ITEMS: i32 = 259;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;

fn utf16_text(buf: &[u8]) -> Option<String> {
    let units: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16(&units).ok() // fallback: text that is not UTF-16 is reported by the caller as not text
}

/// One string value of a registry key (the key's default value if `name` is None), read only. None if the key or value is not there.
fn reg_string(root: Handle, sub: &str, name: Option<&str>) -> Result<Option<String>, String> {
    let mut key: Handle = 0;
    // SAFETY: NUL-ended name, a writable handle slot, closed below
    let rc = unsafe { RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ, &mut key) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != 0 {
        return Err(format!("cannot read the registry key {sub} (Windows error {rc})"));
    }
    let wname = name.map(wide);
    let np = wname.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()); // fallback: no name is the key's default value, as the registry means it
    let mut len = 0u32;
    // SAFETY: the key just opened; only the size is asked
    let rc = unsafe { RegQueryValueExW(key, np, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut len) };
    let result = if rc == ERROR_FILE_NOT_FOUND {
        Ok(None)
    } else if rc != 0 {
        Err(format!("cannot read a value of {sub} (Windows error {rc})"))
    } else {
        let mut buf = vec![0u8; len as usize];
        // SAFETY: a buffer of the size just asked for
        let rc = unsafe { RegQueryValueExW(key, np, std::ptr::null_mut(), std::ptr::null_mut(), buf.as_mut_ptr(), &mut len) };
        if rc != 0 {
            Err(format!("cannot read a value of {sub} (Windows error {rc})"))
        } else {
            utf16_text(&buf[..len as usize]).map(Some).ok_or_else(|| format!("a value of {sub} is not text"))
        }
    };
    // SAFETY: the key opened above
    unsafe { RegCloseKey(key) };
    result
}

/// A registry key that holds Chrome policies: the hive, the key, and what to call it in a message.
type PolicyPlace = (Handle, String, String);

/// Where Chrome reads policies on Windows: HKLM and HKCU, `Google\Chrome` and `Chromium`, and each one's `Recommended`.
fn policy_places() -> Vec<PolicyPlace> {
    // a test build may name one HKCU key of its own instead, so that a test sets no real policy
    #[cfg(feature = "test-pages")]
    if let Ok(root) = std::env::var("WORKSTATION_HELPER_VPN_POLICY_ROOT") { // fallback: no variable means the real policy places
        return vec![(HKEY_CURRENT_USER, root.clone(), "test root".into()), (HKEY_CURRENT_USER, format!("{root}\\Recommended"), "test root Recommended".into())];
    }
    let mut v = Vec::new();
    for (hive, hname) in [(HKEY_LOCAL_MACHINE, "HKLM"), (HKEY_CURRENT_USER, "HKCU")] {
        for (key, kname) in [("Software\\Policies\\Google\\Chrome", "Chrome"), ("Software\\Policies\\Chromium", "Chromium")] {
            v.push((hive, key.to_string(), format!("{hname} {kname}")));
            v.push((hive, format!("{key}\\Recommended"), format!("{hname} {kname} Recommended")));
        }
    }
    v
}

/// Every value of the policies that can launch a program for a link, in both of Chrome's forms (the policy's own subkey with numbered
/// values, and one value holding JSON), read only.
fn policy_entries_in(places: &[PolicyPlace]) -> Result<Vec<policy::Entry>, String> {
    let mut out = Vec::new();
    for (hive, key, label) in places {
        for name in policy::POLICIES {
            let unread = |e: String| format!("a Chrome policy cannot be read, so the run was not started: {e}");
            if let Some(text) = reg_string(*hive, key, Some(name)).map_err(unread)? {
                out.push(policy::Entry { place: label.clone(), policy: name.to_string(), form: policy::Form::One, text });
            }
            for text in reg_strings(*hive, &format!("{key}\\{name}")).map_err(unread)? {
                out.push(policy::Entry { place: label.clone(), policy: name.to_string(), form: policy::Form::Numbered, text });
            }
        }
    }
    Ok(out)
}

/// Every string value's data under one registry key, read only; a key that is not there gives none.
fn reg_strings(root: Handle, sub: &str) -> Result<Vec<String>, String> {
    let mut key: Handle = 0;
    // SAFETY: NUL-ended name, a writable handle slot, closed below
    let rc = unsafe { RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ, &mut key) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if rc != 0 {
        return Err(format!("cannot read the registry key {sub} (Windows error {rc})"));
    }
    let mut out = Vec::new();
    let mut err = None;
    let mut i = 0u32;
    loop {
        let mut name = vec![0u16; 16384];
        let mut nlen = name.len() as u32;
        let mut data = vec![0u8; 65536];
        let mut dlen = data.len() as u32;
        let mut kind = 0u32;
        // SAFETY: buffers of the sizes given; the key opened above
        let rc = unsafe { RegEnumValueW(key, i, name.as_mut_ptr(), &mut nlen, std::ptr::null_mut(), &mut kind, data.as_mut_ptr(), &mut dlen) };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc != 0 {
            err = Some(format!("cannot list the values of {sub} (Windows error {rc})"));
            break;
        }
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            err = Some(format!("a value of {sub} is not text"));
            break;
        }
        match utf16_text(&data[..dlen as usize]) {
            Some(t) => out.push(t),
            None => {
                err = Some(format!("a value of {sub} is not text"));
                break;
            }
        }
        i += 1;
    }
    // SAFETY: the key opened above
    unsafe { RegCloseKey(key) };
    match err {
        Some(e) => Err(e),
        None => Ok(out),
    }
}
const KEY_READ: u32 = 0x2_0019;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const ERROR_INVALID_PARAMETER: i32 = 87;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_FILE_NOT_FOUND: i32 = 2;

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(hwnd: Handle, verb: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A handle closed when dropped.
struct Owned(Handle);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this program opened and has not closed
        unsafe { CloseHandle(self.0) };
    }
}

/// The Chrome process this helper started: ended only through its own handle.
pub struct WinChild {
    h: Owned,
    pid: u32,
}

impl ChromeProc for WinChild {
    fn alive(&mut self) -> Result<bool, String> {
        // SAFETY: the handle is a process handle this program holds
        match unsafe { WaitForSingleObject(self.h.0, 0) } {
            WAIT_TIMEOUT => Ok(true),
            WAIT_OBJECT_0 => Ok(false),
            WAIT_FAILED => Err(format!("cannot ask whether Chrome (process {}) runs: {}", self.pid, std::io::Error::last_os_error())),
            r => Err(format!("unexpected wait result {r:#x} for Chrome (process {})", self.pid)),
        }
    }
    fn terminate(&mut self) -> Result<(), String> {
        // SAFETY: as above; the process is the one this program started
        if unsafe { TerminateProcess(self.h.0, 1) } == 0 {
            return Err(format!("cannot end Chrome (process {}): {}", self.pid, std::io::Error::last_os_error()));
        }
        Ok(())
    }
    fn pid(&self) -> u32 {
        self.pid
    }
}

/// Stops the handle of this process's standard input, output or error from being inherited by a program started later (so the
/// worker holds nothing of the dashboard's pipe). A missing handle is nothing to do.
fn no_inherit_std(which: u32) -> Result<(), String> {
    // SAFETY: GetStdHandle only reads this process's table; SetHandleInformation acts on a handle of this process
    unsafe {
        let h = GetStdHandle(which);
        if h == 0 || h == -1 {
            return Ok(());
        }
        if SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) == 0 {
            return Err(format!("cannot make a standard handle non-inheritable: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn pipe(inheritable: &SecurityAttributes) -> Result<(Owned, Owned), String> {
    let (mut r, mut w): (Handle, Handle) = (0, 0);
    // SAFETY: two writable handle slots; the attributes outlive the call
    if unsafe { CreatePipe(&mut r, &mut w, inheritable, 0) } == 0 {
        return Err(format!("CreatePipe failed: {}", std::io::Error::last_os_error()));
    }
    Ok((Owned(r), Owned(w)))
}

fn keep_here(h: &Owned) -> Result<(), String> {
    // SAFETY: a handle this program owns
    if unsafe { SetHandleInformation(h.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(format!("cannot make a pipe end non-inheritable: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// One argument as the command line wants it.
fn quote(a: &str) -> Result<String, String> {
    if a.contains('"') {
        return Err(format!("an argument has a quote mark in it: {a}"));
    }
    if a.is_empty() || a.contains(' ') || a.contains('\t') {
        // a trailing backslash would escape the closing quote
        let a = if a.ends_with('\\') { format!("{a}\\") } else { a.to_string() };
        return Ok(format!("\"{a}\""));
    }
    Ok(a.to_string())
}

/// `lpReserved2` for a child that gets NUL as descriptors 0 to 2 and the two pipe ends as 3 and 4.
fn reserved2(nul: Handle, fd3: Handle, fd4: Handle) -> Vec<u8> {
    let table = [(FOPEN | FDEV, nul), (FOPEN | FDEV, nul), (FOPEN | FDEV, nul), (FOPEN | FPIPE, fd3), (FOPEN | FPIPE, fd4)];
    let mut b = Vec::new();
    b.extend_from_slice(&(table.len() as i32).to_le_bytes());
    b.extend(table.iter().map(|(f, _)| *f));
    for (_, h) in table {
        b.extend_from_slice(&(h as i64).to_le_bytes());
    }
    b
}

pub struct WinVpn {
    origin: Instant,
    lock: Option<Owned>,
    mutex_name: String,
}

impl Default for WinVpn {
    fn default() -> WinVpn {
        WinVpn::new()
    }
}

impl WinVpn {
    pub fn new() -> WinVpn {
        let mutex_name = std::env::var("WORKSTATION_HELPER_VPN_MUTEX").unwrap_or_else(|_| MUTEX_NAME.into()); // fallback: the variable is for tests; without it, the real lock's name
        WinVpn { origin: Instant::now(), lock: None, mutex_name }
    }

    fn mutex(&self, owner: bool) -> Result<(Owned, bool), String> {
        let name = wide(&self.mutex_name);
        // SAFETY: a NUL-ended name; no security attributes, so the handle is not inherited
        let h = unsafe { CreateMutexW(std::ptr::null(), i32::from(owner), name.as_ptr()) };
        let err = std::io::Error::last_os_error();
        if h == 0 {
            return Err(format!("cannot create the run lock {}: {err}", self.mutex_name));
        }
        Ok((Owned(h), err.raw_os_error() == Some(ERROR_ALREADY_EXISTS)))
    }
}

impl VpnPlatform for WinVpn {
    type B = CdpBrowser<WinChild>;

    fn wall(&self) -> UnixSecs {
        crate::now()
    }

    fn mono(&self) -> Mono {
        Mono::since(self.origin)
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn pid_alive(&mut self, pid: u32) -> Result<bool, String> {
        // SAFETY: a plain query; the handle opened is closed below
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h == 0 {
            let e = std::io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(ERROR_INVALID_PARAMETER) => Ok(false), // no such process
                Some(ERROR_ACCESS_DENIED) => Ok(true),      // it exists but is not ours to ask
                _ => Err(format!("cannot ask about process {pid}: {e}")),
            };
        }
        let h = Owned(h);
        let mut code = 0u32;
        // SAFETY: a process handle just opened and a writable u32
        if unsafe { GetExitCodeProcess(h.0, &mut code) } == 0 {
            return Err(format!("cannot read the exit state of process {pid}: {}", std::io::Error::last_os_error()));
        }
        Ok(code == STILL_ACTIVE)
    }

    fn screen(&mut self) -> Result<crate::vpn::Screen, String> {
        let mut own = 0u32;
        // SAFETY: a writable u32; the current process id is always valid
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut own) } == 0 {
            return Err("ProcessIdToSessionId failed".into());
        }
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut bytes = 0u32;
        // SAFETY: the current server (0), our own session, an out pointer and size; the buffer is freed below
        let ok = unsafe { WTSQuerySessionInformationW(0, own, WTS_SESSION_INFO_EX, &mut buf, &mut bytes) };
        if ok == 0 || buf.is_null() || bytes < 20 {
            return Err("WTSQuerySessionInformation failed".into());
        }
        // SAFETY: the buffer holds `bytes` (at least 20) readable bytes until WTSFreeMemory
        let (level, state, flags) = unsafe {
            let b = std::slice::from_raw_parts(buf, 20);
            let at = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
            (at(0), at(12), at(16))
        };
        // SAFETY: freeing the buffer WTSQuerySessionInformationW gave
        unsafe { WTSFreeMemory(buf.cast()) };
        if level != 1 {
            return Err(format!("the session information has level {level}, not 1"));
        }
        Ok(crate::vpn::screen_of(own, state, flags))
    }

    fn scheme_registered(&mut self, scheme: &str) -> Result<bool, String> {
        // a URL scheme has a handler when HKEY_CLASSES_ROOT\<scheme> has a value "URL Protocol" (HKCU\Software\Classes is merged in)
        let mut key: Handle = 0;
        // SAFETY: NUL-ended name, a writable handle slot, closed below
        let rc = unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, wide(scheme).as_ptr(), 0, KEY_READ, &mut key) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if rc != 0 {
            return Err(format!("cannot read the registry for the scheme {scheme} (Windows error {rc})"));
        }
        let mut len = 0u32;
        // SAFETY: the key just opened; only the existence of the value is asked (no data buffer)
        let rc = unsafe { RegQueryValueExW(key, wide("URL Protocol").as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut len) };
        // SAFETY: the key opened above
        unsafe { RegCloseKey(key) };
        match rc {
            0 => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            rc => Err(format!("cannot read the URL Protocol value of the scheme {scheme} (Windows error {rc})")),
        }
    }

    fn try_run_lock(&mut self) -> Result<bool, String> {
        let (h, existed) = self.mutex(true)?;
        if existed {
            return Ok(false); // the handle is closed here; the run that holds the lock is not disturbed
        }
        self.lock = Some(h);
        Ok(true)
    }

    fn release_run_lock(&mut self) {
        self.lock = None; // the handle closes: the mutex is free (abandoned, which the worker's wait takes as free)
    }

    fn wait_run_lock(&mut self, secs: u64) -> Result<(), String> {
        let (h, _) = self.mutex(false)?;
        // SAFETY: the handle is the mutex just opened
        match unsafe { WaitForSingleObject(h.0, (secs * 1000) as u32) } {
            // the one that started this worker ends and leaves the lock abandoned: the worker then owns it, which is the point
            WAIT_OBJECT_0 | WAIT_ABANDONED_0 => {
                self.lock = Some(h);
                Ok(())
            }
            WAIT_TIMEOUT => Err(format!("the run lock was not free within {secs} s")),
            r => Err(format!("waiting for the run lock failed ({r:#x}): {}", std::io::Error::last_os_error())),
        }
    }

    fn scheme_command(&mut self, scheme: &str) -> Result<Option<Found>, String> {
        // the handler Windows uses: the user's choice (UserChoice's ProgId), else HKCU\Software\Classes, else HKCR; all read only
        let uc = format!("Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\{scheme}\\UserChoice");
        if let Some(prog) = reg_string(HKEY_CURRENT_USER, &uc, Some("ProgId"))? {
            if let Some(command) = reg_string(HKEY_CLASSES_ROOT, &format!("{prog}\\shell\\open\\command"), None)? {
                return Ok(Some(Found { command, source: "UserChoice" }));
            }
        }
        if let Some(command) = reg_string(HKEY_CURRENT_USER, &format!("Software\\Classes\\{scheme}\\shell\\open\\command"), None)? {
            return Ok(Some(Found { command, source: "HKCU" }));
        }
        Ok(reg_string(HKEY_CLASSES_ROOT, &format!("{scheme}\\shell\\open\\command"), None)?.map(|command| Found { command, source: "HKCR" }))
    }

    fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String> {
        policy_entries_in(&policy_places())
    }

    fn spawn_worker(&mut self, mode: Mode) -> Result<u32, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find the helper's own file: {e}"))?;
        // the worker must hold nothing of the caller's pipe, or the dashboard would wait for it to end
        for w in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            no_inherit_std(w)?;
        }
        let child = std::process::Command::new(&exe)
            .args(["vpn", if mode == Mode::Start { "run" } else { "run-inspect" }])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        Ok(child.id())
    }

    fn launch_chrome(&mut self, cfg: &Config, profile: &Path, left_secs: u64) -> Result<(Self::B, u32), String> {
        std::fs::create_dir_all(profile).map_err(|e| format!("cannot make {}: {e}", profile.display()))?;
        let mut args = vec![quote(&cfg.chrome)?, quote(&format!("--user-data-dir={}", profile.display()))?, "--remote-debugging-pipe".into(), "--no-first-run".into(), "--no-default-browser-check".into()];
        // no cache of any size, and no page kept for the back button (an old page's frames would count as the current page's)
        args.push("--disk-cache-size=1".into());
        args.push("--media-cache-size=1".into());
        args.push("--disable-features=BackForwardCache".into());
        if cfg.headless {
            args.push("--headless=new".into());
        }
        // for the tests of review 3 only: Chrome's pop-up blocker would stop a page's `window.open`, which the run must be seen to refuse
        if cfg!(feature = "test-pages") && std::env::var_os("WORKSTATION_HELPER_TEST_ALLOW_POPUPS").is_some() {
            args.push("--disable-popup-blocking".into());
        }
        args.push("about:blank".into());
        let mut cmd = wide(&args.join(" "));

        let sa = SecurityAttributes { n_length: std::mem::size_of::<SecurityAttributes>() as u32, lp_security_descriptor: std::ptr::null_mut(), b_inherit_handle: 1 };
        let (to_chrome_r, to_chrome_w) = pipe(&sa)?; // Chrome's descriptor 3 reads; this program writes
        let (from_chrome_r, from_chrome_w) = pipe(&sa)?; // Chrome's descriptor 4 writes; this program reads
        keep_here(&to_chrome_w)?;
        keep_here(&from_chrome_r)?;
        let nul = std::fs::OpenOptions::new().read(true).write(true).open("NUL").map_err(|e| format!("cannot open NUL: {e}"))?;
        let nul = Owned({
            use std::os::windows::io::IntoRawHandle as _;
            nul.into_raw_handle() as Handle
        });
        // SAFETY: NUL's handle is this program's own
        if unsafe { SetHandleInformation(nul.0, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(format!("cannot make NUL inheritable: {}", std::io::Error::last_os_error()));
        }
        let mut table = reserved2(nul.0, to_chrome_r.0, from_chrome_w.0);
        // SAFETY: all-zero is a valid StartupInfoW; the fields set below are the ones CreateProcessW reads
        let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
        si.cb = std::mem::size_of::<StartupInfoW>() as u32;
        si.dw_flags = STARTF_USESTDHANDLES;
        si.h_std_input = nul.0;
        si.h_std_output = nul.0;
        si.h_std_error = nul.0;
        si.cb_reserved2 = table.len() as u16;
        si.lp_reserved2 = table.as_mut_ptr();
        // SAFETY: as above
        let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };
        let app = wide(&cfg.chrome);
        // SAFETY: NUL-ended strings, a writable command line, structures that live through the call; only the pipe ends and NUL in
        // the table are inheritable, so Chrome gets those and nothing else of this program's
        let ok = unsafe { CreateProcessW(app.as_ptr(), cmd.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 1, 0, std::ptr::null(), std::ptr::null(), &mut si, &mut pi) };
        if ok == 0 {
            return Err(format!("CreateProcessW {}: {}", cfg.chrome, std::io::Error::last_os_error()));
        }
        let thread = Owned(pi.h_thread);
        drop(thread);
        let proc = WinChild { h: Owned(pi.h_process), pid: pi.dw_process_id };
        // the child's ends are Chrome's now; these copies close here so that Chrome ending shows as the pipe ending
        drop((to_chrome_r, from_chrome_w, nul));
        // SAFETY: the two ends are handles this program owns; the File takes them over
        let out = unsafe { std::fs::File::from_raw_handle(to_chrome_w.0 as *mut core::ffi::c_void) };
        std::mem::forget(to_chrome_w);
        // SAFETY: as above
        let input = unsafe { std::fs::File::from_raw_handle(from_chrome_r.0 as *mut core::ffi::c_void) };
        std::mem::forget(from_chrome_r);
        let pid = proc.pid;
        let browser = CdpBrowser::connect(Cdp::new(input, out, &cfg.schemes()), proc, Duration::from_secs(left_secs))?;
        Ok((browser, pid))
    }

    fn check_cluster(&mut self) -> Result<Checked, String> {
        Ok(Checked::NotChecked)
    }
}

impl Opener for WinVpn {
    fn open_handoff(&mut self, url: &str, limit: Duration) -> Result<(), String> {
        // ShellExecute may wait on the handler (a dialog, a hung program): it runs on a thread, and its time is limited
        let url = url.to_string();
        let r = crate::vpn::within(limit, move || {
            // SAFETY: NUL-ended strings; no window handle
            unsafe { ShellExecuteW(0, wide("open").as_ptr(), wide(&url).as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) }
        });
        match r {
            None => Err(crate::vpn::OPEN_TIMEOUT.to_string()),
            Some(r) if r <= 32 => Err(format!("ShellExecute could not open the VPN client's link (code {r})")), // the link itself is not named: it may hold a secret
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Away 2: the real session query works on this PC (a read, nothing is changed); a session of the user's, unlocked, is usable.
    #[test]
    fn the_session_state_is_read() {
        let st = WinVpn::new().screen().expect("the session state is readable");
        println!("SCREEN {st:?}");
        assert!(matches!(st, crate::vpn::Screen::Usable | crate::vpn::Screen::Locked), "this test runs in the user's own session: {st:?}");
    }

    /// The registry readers, on a key of this test's own under HKCU (removed after): a string value is read, a key that is not there is
    /// none, and the policy reader names a scheme that one of the values holds.
    #[test]
    fn the_registry_readers_read_strings_and_a_missing_key_is_none() {
        let sub = format!("Software\\Classes\\winhelp-test-reg-{}", std::process::id());
        let key = format!("HKCU\\{sub}");
        let reg = |args: &[&str]| assert!(std::process::Command::new("reg").args(args).output().unwrap().status.success(), "reg {args:?}");
        assert_eq!(reg_strings(HKEY_CURRENT_USER, &sub).unwrap(), Vec::<String>::new(), "no key: no values");
        assert_eq!(reg_string(HKEY_CURRENT_USER, &sub, None).unwrap(), None);
        reg(&["add", &key, "/v", "1", "/d", "f5-vpn-test://*", "/f"]);
        reg(&["add", &key, "/v", "2", "/d", "other", "/f"]);
        reg(&["add", &key, "/ve", "/d", "dflt", "/f"]);
        let r = std::panic::catch_unwind(|| {
            let mut v = reg_strings(HKEY_CURRENT_USER, &sub).unwrap();
            v.sort();
            assert_eq!(v, ["dflt", "f5-vpn-test://*", "other"]);
            assert_eq!(reg_string(HKEY_CURRENT_USER, &sub, Some("2")).unwrap().as_deref(), Some("other"));
            assert_eq!(reg_string(HKEY_CURRENT_USER, &sub, None).unwrap().as_deref(), Some("dflt"));
            assert_eq!(reg_string(HKEY_CURRENT_USER, &sub, Some("3")).unwrap(), None);
        });
        reg(&["delete", &key, "/f"]);
        r.unwrap();
        assert!(!std::process::Command::new("reg").args(["query", &key]).output().unwrap().status.success(), "the test key is gone");
        // no Chrome policy of this PC names a made-up scheme (read only)
        let held = WinVpn::new().policy_entries().unwrap();
        assert!(!policy::judge(&held, &["winhelp-no-such-scheme"], &[]).unwrap());
    }

    /// Both forms Chrome reads on Windows (the policy's own subkey with numbered values, and one value of JSON), under `Chrome`, `Chromium`
    /// and each one's `Recommended`, on a key of this test's own under HKCU (removed after). Nothing real is set.
    #[test]
    fn the_policy_reader_reads_both_forms_and_every_place_and_refuses_a_value_that_is_not_text() {
        let root = format!("Software\\winhelp-test-policy-{}", std::process::id());
        let reg = |args: &[&str]| assert!(std::process::Command::new("reg").arg("add").args(args).arg("/f").output().unwrap().status.success(), "reg add {args:?}");
        let key = |sub: &str| format!("HKCU\\{root}\\{sub}");
        let json = r#"[{"allowed_origins":["*"],"protocol":"f5-vpn-test"}]"#;
        reg(&[&key("Google\\Chrome"), "/v", "AutoLaunchProtocolsFromOrigins", "/t", "REG_SZ", "/d", json]);
        reg(&[&key("Google\\Chrome\\URLAllowlist"), "/v", "1", "/t", "REG_SZ", "/d", "vpn.test"]);
        reg(&[&key("Chromium\\Recommended"), "/v", "URLAllowlist", "/t", "REG_SZ", "/d", r#"["example.org"]"#]);
        reg(&[&key("Chromium\\Recommended\\URLAllowlist"), "/v", "7", "/t", "REG_SZ", "/d", "f5-vpn-test://*"]);
        let places = |names: &[&str]| -> Vec<PolicyPlace> { names.iter().map(|n| (HKEY_CURRENT_USER, format!("{root}\\{n}"), format!("test {n}"))).collect() };
        let all = ["Google\\Chrome", "Google\\Chrome\\Recommended", "Chromium", "Chromium\\Recommended"];
        let r = std::panic::catch_unwind(|| {
            let mut got = policy_entries_in(&places(&all)).unwrap();
            got.sort_by(|a, b| (a.place.clone(), a.policy.clone(), a.text.clone()).cmp(&(b.place.clone(), b.policy.clone(), b.text.clone())));
            let shown: Vec<(String, String, bool, String)> = got.iter().map(|e| (e.place.clone(), e.policy.clone(), e.form == policy::Form::One, e.text.clone())).collect();
            assert_eq!(
                shown,
                [
                    ("test Chromium\\Recommended".to_string(), "URLAllowlist".to_string(), true, r#"["example.org"]"#.to_string()),
                    ("test Chromium\\Recommended".to_string(), "URLAllowlist".to_string(), false, "f5-vpn-test://*".to_string()),
                    ("test Google\\Chrome".to_string(), "AutoLaunchProtocolsFromOrigins".to_string(), true, json.to_string()),
                    ("test Google\\Chrome".to_string(), "URLAllowlist".to_string(), false, "vpn.test".to_string()),
                ]
            );
            // each place on its own judges as the policy documentation says
            let judge = |names: &[&str], schemes: &[&str], hosts: &[&str]| policy::judge(&policy_entries_in(&places(names)).unwrap(), schemes, &hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>());
            assert!(judge(&["Google\\Chrome"], &["f5-vpn-test"], &[]).unwrap(), "the JSON value names the scheme");
            assert!(!judge(&["Google\\Chrome"], &["f5-other"], &["elsewhere.test"]).unwrap());
            assert!(judge(&["Google\\Chrome"], &["f5-other"], &["vpn.test"]).unwrap(), "the numbered value is the configured host");
            assert!(judge(&["Chromium\\Recommended"], &["f5-vpn-test"], &[]).unwrap(), "Recommended is read");
            assert!(!judge(&["Chromium"], &["f5-vpn-test"], &["vpn.test"]).unwrap(), "no value under Chromium itself");
            // a value that is not text (a number) cannot be judged: an error
            reg(&[&key("Chromium\\URLAllowlist"), "/v", "1", "/t", "REG_DWORD", "/d", "1"]);
            let e = policy_entries_in(&places(&["Chromium"])).unwrap_err();
            assert!(e.contains("Chrome policy cannot be read") && e.contains("not text"), "{e}");
        });
        let o = std::process::Command::new("reg").args(["delete", &format!("HKCU\\{root}"), "/f"]).output().unwrap();
        assert!(o.status.success());
        r.unwrap();
        assert!(!std::process::Command::new("reg").args(["query", &format!("HKCU\\{root}")]).output().unwrap().status.success(), "the test key is gone");
    }

    #[test]
    fn the_run_lock_is_held_by_one_at_a_time() {
        std::env::set_var("WORKSTATION_HELPER_VPN_MUTEX", format!(r"Local\AgentWorkstationVpnTest{}", std::process::id()));
        let mut a = WinVpn::new();
        let mut b = WinVpn::new();
        assert!(a.try_run_lock().unwrap());
        assert!(!b.try_run_lock().unwrap(), "a second start finds it taken");
        drop(a);
        assert!(b.try_run_lock().unwrap(), "free again once the first ends");
    }

    #[test]
    fn processes_and_schemes_are_told_apart() {
        let mut w = WinVpn::new();
        assert!(w.pid_alive(std::process::id()).unwrap());
        let mut c = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        assert!(!w.pid_alive(pid).unwrap(), "an ended process we started");
        assert!(!w.scheme_registered("f5-vpn-test-never-registered").unwrap());
        assert!(w.scheme_registered("http").unwrap());
    }

    #[test]
    fn quoting_and_the_descriptor_table() {
        assert_eq!(quote(r"C:\Program Files\x.exe").unwrap(), "\"C:\\Program Files\\x.exe\"");
        assert_eq!(quote("--a").unwrap(), "--a");
        assert!(quote("a\"b").is_err());
        let t = reserved2(1, 2, 3);
        assert_eq!(i32::from_le_bytes(t[..4].try_into().unwrap()), 5);
        assert_eq!(&t[4..9], &[FOPEN | FDEV, FOPEN | FDEV, FOPEN | FDEV, FOPEN | FPIPE, FOPEN | FPIPE]);
        assert_eq!(t.len(), 4 + 5 + 5 * 8);
        assert_eq!(i64::from_le_bytes(t[9 + 3 * 8..9 + 4 * 8].try_into().unwrap()), 2);
    }
}
