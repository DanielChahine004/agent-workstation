//! Windows side of the VPN reconnect (`vpn.rs`): the run lock (a named mutex), the detached worker, Chrome with its DevTools pipe on fds 3
//! and 4, the client-process check, the live view's named pipe. Win32 by extern declarations, no crates, as in `win.rs`.
//!
//! Chrome's `--remote-debugging-pipe` reads its commands from C runtime file descriptor 3 and writes its answers to 4. Windows passes
//! descriptors to a child in `STARTUPINFO.lpReserved2` (a count, one flag byte per descriptor, then one handle per descriptor), which
//! `Command` cannot set, so Chrome is started with `CreateProcessW` here.
use crate::cdp::{Cdp, CdpBrowser, ChromeProc};
use crate::policy;
use crate::vpn::{Config, ViewLink, ViewPipes, VpnPlatform};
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
}

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(key: Handle, sub: *const u16, options: u32, sam: u32, out: *mut Handle) -> i32;
    fn RegQueryValueExW(key: Handle, name: *const u16, reserved: *mut u32, kind: *mut u32, data: *mut u8, len: *mut u32) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
    fn RegEnumValueW(key: Handle, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, kind: *mut u32, data: *mut u8, data_len: *mut u32) -> i32;
}

/// Registry roots, sign-extended as Windows defines them.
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

#[link(name = "kernel32")]
extern "system" {
    fn GetProcessTimes(h: Handle, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn CreateNamedPipeW(name: *const u16, open_mode: u32, pipe_mode: u32, max_instances: u32, out_size: u32, in_size: u32, default_timeout: u32, attrs: *const SecurityAttributes) -> Handle;
    fn ConnectNamedPipe(h: Handle, overlapped: *mut core::ffi::c_void) -> i32;
    fn DisconnectNamedPipe(h: Handle) -> i32;
    fn PeekNamedPipe(h: Handle, buf: *mut u8, len: u32, read: *mut u32, avail: *mut u32, left: *mut u32) -> i32;
    fn ReadFile(h: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut core::ffi::c_void) -> i32;
    fn WriteFile(h: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut core::ffi::c_void) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn LocalFree(p: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    fn FlushFileBuffers(h: Handle) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(token: Handle, class: u32, info: *mut u8, len: u32, ret_len: *mut u32) -> i32;
    fn ConvertSidToStringSidW(sid: *const core::ffi::c_void, out: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl: *const u16, revision: u32, out: *mut *mut core::ffi::c_void, size: *mut u32) -> i32;
}

const TOKEN_QUERY: u32 = 0x8;
const TOKEN_USER_CLASS: u32 = 1;
const PIPE_ACCESS_DUPLEX: u32 = 3;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const PIPE_TYPE_BYTE_NOWAIT_LOCAL_ONLY: u32 = 0x1 | 0x8; // PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS (byte type and read mode are 0)
const ERROR_PIPE_LISTENING: i32 = 536;
const ERROR_PIPE_CONNECTED: i32 = 535;
const ERROR_BROKEN_PIPE: i32 = 109;
const ERROR_NO_DATA: i32 = 232;
const PIPE_BUFFER: u32 = 4 << 20;

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(alg: *mut core::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
}
extern "system" {
    fn CreateJobObjectW(attrs: *const SecurityAttributes, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: u32, info: *const core::ffi::c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn QueryInformationJobObject(job: Handle, class: u32, info: *mut core::ffi::c_void, len: u32, ret_len: *mut u32) -> i32;
    fn QueryFullProcessImageNameW(process: Handle, flags: u32, name: *mut u16, size: *mut u32) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
}
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
const CREATE_SUSPENDED: u32 = 0x4;
const JOB_OBJECT_EXTENDED_LIMIT_CLASS: u32 = 9;
const JOB_OBJECT_PROCESS_ID_LIST_CLASS: u32 = 3;
const PROCESS_TERMINATE: u32 = 0x1;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const PROCESS_QUERY_INFORMATION: u32 = 0x400;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

/// 128 random bits from the system's generator, as 32 hex digits.
fn random_hex() -> Result<String, String> {
    let mut b = [0u8; 16];
    // SAFETY: a writable buffer of the stated length; the system-preferred generator takes no algorithm handle
    let st = unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), b.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if st != 0 {
        return Err(format!("the system's random generator failed ({st:#x})"));
    }
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A job object that ends every process in it when its last handle closes: Chrome and its children die with the worker, however the
/// worker ends.
fn kill_on_close_job() -> Result<Owned, String> {
    // SAFETY: no attributes (not inheritable) and no name
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job == 0 {
        return Err(format!("cannot make the job object: {}", std::io::Error::last_os_error()));
    }
    let job = Owned(job);
    // JOBOBJECT_EXTENDED_LIMIT_INFORMATION is 144 bytes on x64; its LimitFlags are the 4 bytes at offset 16
    let mut info = [0u64; 18];
    info[2] = u64::from(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
    // SAFETY: the job just made, and a zeroed buffer of the structure's size with the one flag set
    if unsafe { SetInformationJobObject(job.0, JOB_OBJECT_EXTENDED_LIMIT_CLASS, info.as_ptr().cast(), 144) } == 0 {
        return Err(format!("cannot set the job object's limit: {}", std::io::Error::last_os_error()));
    }
    Ok(job)
}
/// FILETIME ticks (100 ns) from 1601 to 1970, and per second.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
const FILETIME_PER_SEC: u64 = 10_000_000;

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
    /// Chrome's job: closing it (when the worker ends, however it does) ends Chrome and everything it started.
    job: Owned,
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
    fn release_client(&mut self, client_exe: &str, since: UnixSecs) -> Result<(), String> {
        let began = Instant::now();
        loop {
            let mut others = 0;
            for pid in job_pids(self.job.0)? {
                if is_client(pid, client_exe, since)? {
                    continue;
                }
                others += 1;
                end_process(pid)?;
            }
            if others == 0 {
                break;
            }
            if began.elapsed() > Duration::from_secs(10) {
                return Err("processes of Chrome's job did not end within 10 s".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // nothing but the client is in the job: its kill is lifted, and the worker may end
        let info = [0u64; 18];
        // SAFETY: the job this child owns and a zeroed limit structure of the size the call reads
        if unsafe { SetInformationJobObject(self.job.0, JOB_OBJECT_EXTENDED_LIMIT_CLASS, info.as_ptr().cast(), 144) } == 0 {
            return Err(format!("cannot lift the job object's kill: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

/// The ids of the processes in a job.
fn job_pids(job: Handle) -> Result<Vec<u32>, String> {
    // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts (assigned, listed) and then the ids, as pointer-sized numbers
    let mut buf = [0u64; 1026];
    // SAFETY: the job and a writable buffer of the stated size
    if unsafe { QueryInformationJobObject(job, JOB_OBJECT_PROCESS_ID_LIST_CLASS, buf.as_mut_ptr().cast(), std::mem::size_of_val(&buf) as u32, std::ptr::null_mut()) } == 0 {
        return Err(format!("cannot list the job's processes: {}", std::io::Error::last_os_error()));
    }
    let listed = (buf[0] >> 32) as usize;
    Ok(buf[1..1 + listed.min(1024)].iter().map(|&x| x as u32).collect())
}

/// Whether the process is the client: its program's file name is `client_exe` (any case) and it started at or after `since`.
fn is_client(pid: u32, client_exe: &str, since: UnixSecs) -> Result<bool, String> {
    // SAFETY: a plain query; the handle opened is closed by Owned
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h == 0 {
        return Ok(false); // gone, or not ours to ask: not the client
    }
    let h = Owned(h);
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    // SAFETY: a process handle and a writable buffer with its length
    if unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut n) } == 0 {
        return Ok(false);
    }
    let path = String::from_utf16_lossy(&buf[..n as usize]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or_default(); // fallback: a path with no separator is its own name
    Ok(name.eq_ignore_ascii_case(client_exe) && process_start(pid)?.is_some_and(|t| t >= since))
}

/// Ends one process of the job by its id (one that is already gone is no error).
fn end_process(pid: u32) -> Result<(), String> {
    // SAFETY: a plain open for ending; closed by Owned
    let h = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h == 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(ERROR_INVALID_PARAMETER) => Ok(()),
            _ => Err(format!("cannot open process {pid} to end it: {}", std::io::Error::last_os_error())),
        };
    }
    let h = Owned(h);
    // SAFETY: the handle just opened
    if unsafe { TerminateProcess(h.0, 1) } == 0 {
        return Err(format!("cannot end process {pid}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// A process's creation time, as a FILETIME number.
fn creation_filetime(h: Handle) -> Result<u64, String> {
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: a process handle and four writable FILETIME-sized slots
    if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return Err(format!("cannot read a process's creation time: {}", std::io::Error::last_os_error()));
    }
    Ok(c)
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
        // the variable exists in a `test-pages` build only: a release helper has no switch that moves its lock or its channel
        let mutex_name = if cfg!(feature = "test-pages") { std::env::var("WORKSTATION_HELPER_VPN_MUTEX").unwrap_or_else(|_| MUTEX_NAME.into()) } else { MUTEX_NAME.into() }; // fallback: no variable means the real lock's name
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
    type L = WinLink;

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

    fn pid_created(&mut self, pid: u32) -> Result<Option<u64>, String> {
        // SAFETY: a plain query; the handle opened is closed by Owned
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h == 0 {
            let e = std::io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(ERROR_INVALID_PARAMETER | ERROR_ACCESS_DENIED) => Ok(None), // gone, or not ours to ask: not ours
                _ => Err(format!("cannot ask about process {pid}: {e}")),
            };
        }
        let h = Owned(h);
        // SAFETY: a process handle just opened
        if unsafe { WaitForSingleObject(h.0, 0) } == WAIT_OBJECT_0 {
            return Ok(None); // ended, and held open by someone
        }
        creation_filetime(h.0).map(Some)
    }

    fn terminate_pid(&mut self, pid: u32, created: u64) -> Result<(), String> {
        // SAFETY: a plain open for ending; closed by Owned
        let h = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h == 0 {
            return Err(format!("cannot open process {pid} to end it: {}", std::io::Error::last_os_error()));
        }
        let h = Owned(h);
        if creation_filetime(h.0)? != created {
            return Err(format!("process {pid} is not the one the marker names"));
        }
        // SAFETY: the handle just opened, of the process checked above
        if unsafe { TerminateProcess(h.0, 1) } == 0 {
            return Err(format!("cannot end process {pid}: {}", std::io::Error::last_os_error()));
        }
        Ok(())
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

    fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String> {
        policy_entries_in(&policy_places())
    }

    fn spawn_worker(&mut self) -> Result<u32, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find the helper's own file: {e}"))?;
        // the worker must hold nothing of the caller's pipe, or the dashboard would wait for it to end
        for w in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            no_inherit_std(w)?;
        }
        let child = std::process::Command::new(&exe)
            .args(["vpn", "run"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        Ok(child.id())
    }

    fn launch_chrome(&mut self, cfg: &Config, profile: &Path, left_secs: u64, made: &mut dyn FnMut(u32, u64) -> Result<(), String>) -> Result<(Self::B, u32), String> {
        std::fs::create_dir_all(profile).map_err(|e| format!("cannot make {}: {e}", profile.display()))?;
        let mut args = vec![quote(&cfg.chrome)?, quote(&format!("--user-data-dir={}", profile.display()))?, "--remote-debugging-pipe".into(), "--no-first-run".into(), "--no-default-browser-check".into()];
        // no cache of any size, and no page kept for the back button (an old page's frames would count as the current page's)
        args.push("--disk-cache-size=1".into());
        args.push("--media-cache-size=1".into());
        args.push("--disable-features=BackForwardCache,AutofillServerCommunication".into());
        // nothing is reported or kept: no crash report, no dump
        args.push("--disable-crash-reporter".into());
        args.push("--disable-breakpad".into());
        args.push("--headless=new".into());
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
        let job = kill_on_close_job()?;
        // suspended, so that it is in the job before it runs a single instruction (and before it can start a child)
        let ok = unsafe { CreateProcessW(app.as_ptr(), cmd.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 1, CREATE_SUSPENDED, std::ptr::null(), std::ptr::null(), &mut si, &mut pi) };
        if ok == 0 {
            return Err(format!("CreateProcessW {}: {}", cfg.chrome, std::io::Error::last_os_error()));
        }
        let thread = Owned(pi.h_thread);
        let proc = WinChild { h: Owned(pi.h_process), pid: pi.dw_process_id, job };
        // the marker names this Chrome (id and creation time) while it is suspended: a worker that dies from here on leaves a marker that
        // a later start can match to the very process
        let made_ok = creation_filetime(proc.h.0).and_then(|created| made(proc.pid, created));
        if let Err(e) = made_ok {
            // SAFETY: the suspended process just made; it is ended unrun
            unsafe { TerminateProcess(proc.h.0, 1) };
            return Err(format!("cannot record Chrome before it runs: {e}"));
        }
        // SAFETY: the job and the process just made, both this program's own
        if unsafe { AssignProcessToJobObject(proc.job.0, proc.h.0) } == 0 {
            let e = std::io::Error::last_os_error();
            // SAFETY: the suspended process just made; it is ended unrun
            unsafe { TerminateProcess(proc.h.0, 1) };
            return Err(format!("cannot put Chrome in its job object: {e}"));
        }
        // SAFETY: the suspended thread just made
        if unsafe { ResumeThread(thread.0) } == u32::MAX {
            let e = std::io::Error::last_os_error();
            // SAFETY: as above
            unsafe { TerminateProcess(proc.h.0, 1) };
            return Err(format!("cannot start Chrome's thread: {e}"));
        }
        drop(thread);
        // the child's ends are Chrome's now; these copies close here so that Chrome ending shows as the pipe ending
        drop((to_chrome_r, from_chrome_w, nul));
        // SAFETY: the two ends are handles this program owns; the File takes them over
        let out = unsafe { std::fs::File::from_raw_handle(to_chrome_w.0 as *mut core::ffi::c_void) };
        std::mem::forget(to_chrome_w);
        // SAFETY: as above
        let input = unsafe { std::fs::File::from_raw_handle(from_chrome_r.0 as *mut core::ffi::c_void) };
        std::mem::forget(from_chrome_r);
        let pid = proc.pid;
        let browser = CdpBrowser::connect(Cdp::new(input, out, &cfg.scheme), proc, Duration::from_secs(left_secs), cfg.origins())?;
        Ok((browser, pid))
    }

    fn client_started_since(&mut self, exe: &str, since: UnixSecs) -> Result<bool, String> {
        let want = exe.strip_suffix(".exe").or_else(|| exe.strip_suffix(".EXE")).unwrap_or(exe); // fallback: a name already without .exe is used as it is
        for p in crate::win::processes()? {
            if !p.name.eq_ignore_ascii_case(want) {
                continue;
            }
            // a process that ended between the list and the question is no client
            if process_start(p.pid)?.is_some_and(|started| started >= since) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn view_listen(&mut self, dirs: &crate::vpn::Dirs) -> Result<WinLink, String> {
        // a name nobody can guess, made for this run and kept only in the user's own folder
        let name = format!("{PIPE_PREFIX}{}", random_hex()?);
        let mut link = WinLink::listen(&name)?;
        let file = dirs.view_pipe();
        std::fs::write(&file, format!("{name}\n")).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        link.file = Some(file);
        Ok(link)
    }

    fn view_connect(&mut self, dirs: &crate::vpn::Dirs) -> Result<ViewPipes, String> {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::AsRawHandle as _;
        let named = std::fs::read_to_string(dirs.view_pipe()).map_err(|e| format!("no run owns the live view's channel ({})", e.kind()))?;
        let name = named.trim();
        if !pipe_name_ok(name) {
            return Err("the live view's channel file is not one this helper wrote".into());
        }
        let worker = crate::vpn::worker_pid(dirs)?;
        if worker == 0 {
            return Err("no worker is known for the live view's channel".into());
        }
        // the server may learn who the viewer is, and nothing more: a channel that is not the worker's cannot act as this user
        let f = std::fs::OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).open(name).map_err(|e| format!("no run owns the live view's channel ({})", e.kind()))?;
        let mut server = 0u32;
        // SAFETY: the pipe handle just opened and a writable process id
        if unsafe { GetNamedPipeServerProcessId(f.as_raw_handle() as Handle, &mut server) } == 0 {
            return Err(format!("cannot tell who owns the live view's channel: {}", std::io::Error::last_os_error()));
        }
        if server != worker {
            return Err("the live view's channel is not the worker's: nothing was sent".into());
        }
        // SAFETY: a plain open of the worker's process for a query; closed by Owned
        let h = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, 0, worker) };
        if h == 0 {
            return Err(format!("cannot ask who the worker runs as: {}", std::io::Error::last_os_error()));
        }
        let h = Owned(h);
        if process_sid_text(h.0)? != user_sid_text()? {
            return Err("the live view's channel is not the worker's: it runs as another user; nothing was sent".into());
        }
        let w = f.try_clone().map_err(|e| format!("cannot use the live view's channel: {e}"))?;
        Ok((Box::new(std::io::BufReader::new(PollRead(f))), Box::new(w)))
    }
}

/// When the process started, in Unix seconds; None if it has ended (or is not ours to ask).
fn process_start(pid: u32) -> Result<Option<UnixSecs>, String> {
    // SAFETY: a plain query; the handle opened is closed by Owned
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h == 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(ERROR_INVALID_PARAMETER | ERROR_ACCESS_DENIED) => Ok(None),
            _ => Err(format!("cannot ask about process {pid}: {}", std::io::Error::last_os_error())),
        };
    }
    let h = Owned(h);
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: a process handle just opened and four writable FILETIME-sized slots
    if unsafe { GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return Err(format!("cannot read the start time of process {pid}: {}", std::io::Error::last_os_error()));
    }
    Ok(Some(((c.saturating_sub(FILETIME_UNIX_EPOCH)) / FILETIME_PER_SEC) as UnixSecs))
}

/// The prefix of every live view channel name; after it come 32 random hex digits.
const PIPE_PREFIX: &str = r"\\.\pipe\winhelp-vpn-view-";

/// Whether a name read from the channel file is a channel name this helper makes.
fn pipe_name_ok(name: &str) -> bool {
    name.strip_prefix(PIPE_PREFIX).is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// The current user's SID as text, for the pipe's access list.
fn user_sid_text() -> Result<String, String> {
    // SAFETY: the pseudo handle of this process
    process_sid_text(unsafe { GetCurrentProcess() })
}

/// The user a process runs as, as SID text (the process handle needs query access).
fn process_sid_text(process: Handle) -> Result<String, String> {
    let mut tok: Handle = 0;
    // SAFETY: a process handle the caller holds, a writable handle slot, closed by Owned
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut tok) } == 0 {
        return Err(format!("cannot open the process token: {}", std::io::Error::last_os_error()));
    }
    let tok = Owned(tok);
    let mut buf = vec![0u8; 512];
    let mut len = 0u32;
    // SAFETY: a token just opened, a buffer of the stated size, a writable length
    if unsafe { GetTokenInformation(tok.0, TOKEN_USER_CLASS, buf.as_mut_ptr(), buf.len() as u32, &mut len) } == 0 {
        return Err(format!("cannot read the user of the process token: {}", std::io::Error::last_os_error()));
    }
    // TOKEN_USER starts with a pointer to the SID
    // SAFETY: the buffer holds a TOKEN_USER just written by the call above (its first field is the SID pointer)
    let sid = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const *const core::ffi::c_void) };
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: a SID inside the buffer; the string the call allocates is freed below
    if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
        return Err(format!("cannot write the user's SID as text: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: a NUL-ended string allocated by the call
    let text = unsafe {
        let mut n = 0;
        while *out.add(n) != 0 {
            n += 1;
        }
        let t = String::from_utf16_lossy(std::slice::from_raw_parts(out, n));
        LocalFree(out as *mut core::ffi::c_void);
        t
    };
    Ok(text)
}

/// The worker's side of the live view: a named pipe whose access list allows the current user only, one instance, local clients only.
/// Lines are read by polling (the handle is never blocked on a read, so a write is never held up behind one).
pub struct WinLink {
    pipe: Owned,
    connected: bool,
    pending: Vec<u8>,
    /// The file that names this channel; removed when the link ends.
    file: Option<std::path::PathBuf>,
}

impl Drop for WinLink {
    fn drop(&mut self) {
        if let Some(f) = &self.file {
            // fallback: a channel file that cannot be removed is left; it names a pipe that no longer exists
            let _ = std::fs::remove_file(f);
        }
    }
}

impl WinLink {
    fn listen(name: &str) -> Result<WinLink, String> {
        let sddl = format!("D:P(A;;GA;;;{})", user_sid_text()?);
        let mut sd: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: a NUL-ended descriptor string; the descriptor allocated is freed below
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(&sddl).as_ptr(), 1, &mut sd, std::ptr::null_mut()) } == 0 {
            return Err(format!("cannot build the channel's access list: {}", std::io::Error::last_os_error()));
        }
        let sa = SecurityAttributes { n_length: std::mem::size_of::<SecurityAttributes>() as u32, lp_security_descriptor: sd, b_inherit_handle: 0 };
        // SAFETY: a NUL-ended name and attributes that live through the call; the first instance only, so no other process holds the name
        let h = unsafe { CreateNamedPipeW(wide(name).as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_TYPE_BYTE_NOWAIT_LOCAL_ONLY, 1, PIPE_BUFFER, PIPE_BUFFER, 0, &sa) };
        let err = std::io::Error::last_os_error();
        // SAFETY: allocated by the conversion above
        unsafe { LocalFree(sd) };
        if h == -1 {
            return Err(format!("cannot create the live view's channel {name}: {err}"));
        }
        Ok(WinLink { pipe: Owned(h), connected: false, pending: Vec::new(), file: None })
    }
}

impl ViewLink for WinLink {
    fn connected(&mut self) -> Result<bool, String> {
        if self.connected {
            return Ok(true);
        }
        // SAFETY: the pipe this link owns; no overlapped structure (the pipe is in no-wait mode, so the call returns at once)
        let ok = unsafe { ConnectNamedPipe(self.pipe.0, std::ptr::null_mut()) };
        if ok != 0 {
            self.connected = true;
            return Ok(true);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(ERROR_PIPE_CONNECTED) => {
                self.connected = true;
                Ok(true)
            }
            Some(ERROR_PIPE_LISTENING) => Ok(false),
            Some(ERROR_NO_DATA) => {
                // a client came and went before it was seen: let go and listen again
                self.hang_up();
                Ok(false)
            }
            _ => Err(format!("the live view's channel failed: {}", std::io::Error::last_os_error())),
        }
    }

    fn read_line(&mut self) -> Result<Option<String>, String> {
        loop {
            if let Some(i) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=i).collect();
                return String::from_utf8(line[..line.len() - 1].to_vec()).map(Some).map_err(|_| "the viewer sent text that is not UTF-8".to_string());
            }
            if self.pending.len() > crate::view::MAX_LINE {
                return Err("the viewer sent a line that is too long".into());
            }
            let mut avail = 0u32;
            // SAFETY: the pipe this link owns; only the number of waiting bytes is asked
            if unsafe { PeekNamedPipe(self.pipe.0, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) } == 0 {
                return Err(format!("the viewer has gone: {}", std::io::Error::last_os_error()));
            }
            if avail == 0 {
                return Ok(None);
            }
            let mut buf = vec![0u8; avail.min(8192) as usize];
            let mut got = 0u32;
            // SAFETY: a buffer of the stated size and a writable count; `avail` bytes are waiting, so the read returns at once
            if unsafe { ReadFile(self.pipe.0, buf.as_mut_ptr(), buf.len() as u32, &mut got, std::ptr::null_mut()) } == 0 {
                return Err(format!("the viewer has gone: {}", std::io::Error::last_os_error()));
            }
            self.pending.extend_from_slice(&buf[..got as usize]);
        }
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let mut data = line.as_bytes().to_vec();
        data.push(b'\n');
        let mut done = 0usize;
        let began = Instant::now();
        while done < data.len() {
            let mut n = 0u32;
            // SAFETY: the pipe this link owns and a buffer of the stated size
            let ok = unsafe { WriteFile(self.pipe.0, data[done..].as_ptr(), (data.len() - done) as u32, &mut n, std::ptr::null_mut()) };
            if ok == 0 {
                return Err(format!("the viewer has gone: {}", std::io::Error::last_os_error()));
            }
            done += n as usize;
            if done < data.len() {
                // the pipe's buffer is full: a viewer that does not read for `WRITE_SECS` is let go
                if began.elapsed() > Duration::from_secs(crate::view::WRITE_SECS) {
                    return Err(crate::view::CLOSE_VIEWER_STALLED.into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }

    fn hang_up(&mut self) {
        if self.connected {
            // a disconnect throws away what the viewer has not read yet, and the last line (`closed`) must reach it: the flush waits until
            // the viewer has read everything, for a second at most (a viewer that does not read is let go all the same)
            let h = self.pipe.0;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // SAFETY: the pipe's handle, which the disconnect below (or the link's end) releases from this wait
                unsafe { FlushFileBuffers(h) };
                // fallback: nobody waits any more when the second has passed
                let _ = tx.send(());
            });
            // fallback: a flush that does not finish in a second is given up on
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
        // SAFETY: the pipe this link owns; the next client may connect after this
        unsafe { DisconnectNamedPipe(self.pipe.0) };
        self.connected = false;
        self.pending.clear();
    }
}

/// The viewer's reading end: reads only what is already there, waiting in short pauses, so that a write on the same handle is never
/// held up behind a read.
struct PollRead(std::fs::File);

impl std::io::Read for PollRead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsRawHandle as _;
        let h = self.0.as_raw_handle() as Handle;
        loop {
            let mut avail = 0u32;
            // SAFETY: the pipe handle this reader owns; only the number of waiting bytes is asked
            if unsafe { PeekNamedPipe(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) } == 0 {
                let e = std::io::Error::last_os_error();
                return if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) { Ok(0) } else { Err(e) };
            }
            if avail > 0 {
                let n = (avail as usize).min(out.len());
                let mut got = 0u32;
                // SAFETY: a buffer of at least n bytes and a writable count; n bytes are waiting
                if unsafe { ReadFile(h, out.as_mut_ptr(), n as u32, &mut got, std::ptr::null_mut()) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                return Ok(got as usize);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(policy::judge(&held, &["winhelp-no-such-scheme"], &[]).unwrap(), policy::Judged::default());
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
            assert!(judge(&["Google\\Chrome"], &["f5-vpn-test"], &[]).unwrap().auto_allow, "the JSON value names the scheme");
            assert!(!judge(&["Google\\Chrome"], &["f5-other"], &["elsewhere.test"]).unwrap().auto_allow);
            assert!(judge(&["Google\\Chrome"], &["f5-other"], &["vpn.test"]).unwrap().auto_allow, "the numbered value is the configured host");
            assert!(judge(&["Chromium\\Recommended"], &["f5-vpn-test"], &[]).unwrap().auto_allow, "Recommended is read");
            assert!(!judge(&["Chromium"], &["f5-vpn-test"], &["vpn.test"]).unwrap().auto_allow, "no value under Chromium itself");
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

    #[cfg(feature = "test-pages")]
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
        // the client check: this test's own process by name, started after a time long ago, but not after the future
        let me = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_string();
        assert!(w.client_started_since(&me, 0).unwrap(), "a running process of that name started after 1970");
        assert!(!w.client_started_since(&me, crate::now() + 3600).unwrap(), "none started in the future");
        assert!(!w.client_started_since("winhelp-no-such-program.exe", 0).unwrap());
    }

    #[cfg(feature = "test-pages")]
    fn scratch_dirs(name: &str) -> crate::vpn::Dirs {
        let d = std::env::temp_dir().join(format!("winhelp-winvpn-{name}-{}", std::process::id()));
        // fallback: a folder left by an earlier run of this test may not exist; it is made fresh either way
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        crate::vpn::Dirs { root: d }
    }

    /// The last-start file as `vpn start` writes it, naming `worker` as the run's worker.
    #[cfg(feature = "test-pages")]
    fn write_gap_for(d: &crate::vpn::Dirs, worker: u32) {
        std::fs::write(d.gap(), format!("1800000000 1 1 {worker}\n")).unwrap();
    }

    /// The pipe's access list as SDDL text, read from its own handle.
    #[cfg(feature = "test-pages")]
    fn pipe_sddl(link: &WinLink) -> String {
        #[link(name = "advapi32")]
        extern "system" {
            fn GetKernelObjectSecurity(h: Handle, info: u32, sd: *mut u8, len: u32, needed: *mut u32) -> i32;
            fn ConvertSecurityDescriptorToStringSecurityDescriptorW(sd: *const u8, revision: u32, info: u32, out: *mut *mut u16, len: *mut u32) -> i32;
        }
        let mut buf = vec![0u8; 1024];
        let mut needed = 0u32;
        // SAFETY: the pipe handle of the link, a buffer of the stated size, a writable length
        assert!(unsafe { GetKernelObjectSecurity(link.pipe.0, 4, buf.as_mut_ptr(), buf.len() as u32, &mut needed) } != 0, "{}", std::io::Error::last_os_error());
        let mut out: *mut u16 = std::ptr::null_mut();
        // SAFETY: a descriptor just read; the string allocated is freed below
        assert!(unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(buf.as_ptr(), 1, 4, &mut out, std::ptr::null_mut()) } != 0);
        // SAFETY: a NUL-ended string allocated by the call
        unsafe {
            let mut n = 0;
            while *out.add(n) != 0 {
                n += 1;
            }
            let t = String::from_utf16_lossy(std::slice::from_raw_parts(out, n));
            LocalFree(out as *mut core::ffi::c_void);
            t
        }
    }

    /// The live view's pipe: one instance, the current user only, lines both ways at once, a viewer that leaves lets the next one in.
    #[cfg(feature = "test-pages")]
    #[test]
    fn the_view_pipe_is_one_user_one_instance_and_carries_lines_both_ways() {
        use std::io::{BufRead as _, Write as _};
        let dirs = scratch_dirs("pipe");
        write_gap_for(&dirs, std::process::id());
        let mut a = WinVpn::new();
        let mut link = a.view_listen(&dirs).unwrap();
        let name = std::fs::read_to_string(dirs.view_pipe()).unwrap().trim().to_string();
        assert!(pipe_name_ok(&name), "{name}");
        assert!(WinLink::listen(&name).is_err(), "a second listener on the same name is refused");
        assert!(!link.connected().unwrap(), "no viewer yet");
        // the access list: the current user only
        let sddl = pipe_sddl(&link);
        let sid = user_sid_text().unwrap();
        assert!(sddl.starts_with("D:P"), "protected, no inherited entries: {sddl}");
        assert!(sddl.contains(&format!(";;;{sid})")), "{sddl}");
        assert_eq!(sddl.matches("(A;").count(), 1, "one access entry only: {sddl}");
        for broad in [";;;WD)", ";;;BU)", ";;;AU)", ";;;AN)"] {
            assert!(!sddl.contains(broad), "{broad} in {sddl}");
        }
        let (mut from_w, mut to_w) = a.view_connect(&dirs).unwrap();
        for _ in 0..50 {
            if link.connected().unwrap() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(link.connected().unwrap());
        // both ways at once: the viewer blocks reading while another thread writes
        let reader = std::thread::spawn(move || {
            let mut l = String::new();
            from_w.read_line(&mut l).unwrap();
            l
        });
        std::thread::sleep(Duration::from_millis(100));
        to_w.write_all(b"{\"close\":true}\n").unwrap();
        let mut got = None;
        for _ in 0..100 {
            if let Some(l) = link.read_line().unwrap() {
                got = Some(l);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(got.as_deref(), Some("{\"close\":true}"), "a write was not held up behind the viewer's read");
        link.write_line("{\"frame\":\"A\",\"w\":1,\"h\":1}").unwrap();
        assert_eq!(reader.join().unwrap(), "{\"frame\":\"A\",\"w\":1,\"h\":1}\n");
        // a viewer that goes: reading says so; the next one may connect
        drop((to_w, ));
        link.hang_up();
        assert!(!link.connected().unwrap());
        let (_r2, _w2) = a.view_connect(&dirs).unwrap();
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

    /// V1: the channel's name is random per run and not guessable; a pipe made under that name by a process that is not the worker gets
    /// no token (the viewer refuses before sending anything); the channel file goes with the link.
    #[cfg(feature = "test-pages")]
    #[test]
    fn a_channel_made_by_another_process_gets_no_token_and_the_name_is_random() {
        let (d1, d2) = (scratch_dirs("squat1"), scratch_dirs("squat2"));
        let mut a = WinVpn::new();
        write_gap_for(&d1, std::process::id());
        write_gap_for(&d2, std::process::id());
        let (l1, l2) = (a.view_listen(&d1).unwrap(), a.view_listen(&d2).unwrap());
        let (n1, n2) = (std::fs::read_to_string(d1.view_pipe()).unwrap(), std::fs::read_to_string(d2.view_pipe()).unwrap());
        assert_ne!(n1, n2, "a name per run");
        assert!(pipe_name_ok(n1.trim()) && pipe_name_ok(n2.trim()));
        drop(l2);
        assert!(!d2.view_pipe().exists(), "the channel file goes with the link");
        // a squatter holds the name the file gives; the worker the state names is another process (pid + 4, never this one)
        let squat = scratch_dirs("squat3");
        let name = format!("{PIPE_PREFIX}{}", random_hex().unwrap());
        let mut squatter = WinLink::listen(&name).unwrap();
        std::fs::write(squat.view_pipe(), format!("{name}\n")).unwrap();
        write_gap_for(&squat, std::process::id() + 4);
        let e = a.view_connect(&squat).err().expect("a channel of another process is refused");
        assert!(e.contains("not the worker's"), "{e}");
        // nothing was sent: the squatter's pipe has no byte waiting, whatever the viewer would have written
        for _ in 0..5 {
            // the viewer opened the pipe and left at once: a read says it has gone, and never gives a line
            let _ = squatter.connected();
            assert!(!matches!(squatter.read_line(), Ok(Some(_))), "a line reached the squatter");
            std::thread::sleep(Duration::from_millis(20));
        }
        // a file that is not a name this helper makes is refused too
        std::fs::write(squat.view_pipe(), "\\\\.\\pipe\\other\n").unwrap();
        assert!(a.view_connect(&squat).err().unwrap().contains("not one this helper wrote"));
        drop(l1);
    }

    /// V7: a viewer that never reads is let go after 5 s of writing, with the fixed reason, not held for ever.
    #[cfg(feature = "test-pages")]
    #[test]
    fn a_viewer_that_never_reads_is_let_go_after_5_s() {
        let dirs = scratch_dirs("stall");
        write_gap_for(&dirs, std::process::id());
        let mut a = WinVpn::new();
        let mut link = a.view_listen(&dirs).unwrap();
        let (_from_w, _to_w) = a.view_connect(&dirs).unwrap(); // connected, and never reads
        for _ in 0..50 {
            if link.connected().unwrap() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let line = "x".repeat(1 << 20);
        let began = Instant::now();
        let mut err = None;
        for _ in 0..40 {
            if let Err(e) = link.write_line(&line) {
                err = Some(e);
                break;
            }
        }
        let took = began.elapsed();
        assert_eq!(err.as_deref(), Some("viewer_stalled"));
        assert!(took >= Duration::from_secs(5) && took < Duration::from_secs(9), "{took:?}");
    }

    /// S2: the job object ends what is in it when its last handle closes (what the worker's end does to Chrome).
    #[test]
    fn a_process_in_the_kill_on_close_job_ends_when_the_job_closes() {
        use std::os::windows::io::AsRawHandle as _;
        let job = kill_on_close_job().unwrap();
        let mut child = std::process::Command::new("ping").args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        // SAFETY: the job just made and the child's own handle
        assert_ne!(unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as Handle) }, 0, "{}", std::io::Error::last_os_error());
        assert!(child.try_wait().unwrap().is_none(), "the child runs while the job is open");
        let began = Instant::now();
        drop(job);
        let ended = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if began.elapsed() > Duration::from_secs(2) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if !ended {
            child.kill().unwrap(); // the test's own child, by its handle
        }
        assert!(ended, "the child was still running 2 s after the job closed");
    }
}
