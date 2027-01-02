//! The one-shot status the CLI prints (`ls`, `top`, `json`): job records with live readings, the machine, the projects.
//! Python's `Sampler().status()` (job.py:12448-12900), without the agents scan (stage 4) and the disk reading.

use super::cores::{self, CorePct, JobRates, Rates};
use super::ctx::{Ctx, Res};
use super::held::{dead_dep, disk_getter};
use super::text::{fail_kind, job_name, show_on};
use crate::core::record::{lane_of, Lane};
use crate::core::record::JobRecord;
use crate::core::state::{JobCache, JobScan};
use crate::core::{when, Error};
use crate::run::backend::{Backend, JobStats};
use crate::run::control::reconcile;
use crate::run::proc;
use crate::run::platform;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Jobs that ended this long ago still show in `job ls`.
pub const RECENT_S: f64 = 24.0 * 3600.0;
/// The display name of a project folder: its `[project_aliases]` entry (old name -> current name) of the config.
fn alias(ctx: &Ctx, n: &str) -> String {
    // fallback: a name with no alias is shown as it is
    ctx.cfg.project_aliases.iter().find(|(a, _)| a == n).map(|(_, b)| b.clone()).unwrap_or_else(|| n.to_string())
}

/// The folders whose first sub-folder names a project: `project_roots`, `win_code`, then `opt_root` (flagged: only a folder the docs
/// scan knows is a project there).
fn bases(ctx: &Ctx) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = ctx.cfg.project_roots.iter().map(|p| (p.display().to_string(), false)).collect();
    if let Some(w) = &ctx.cfg.win_code {
        v.push((w.display().to_string(), false));
    }
    v.push((ctx.cfg.opt_root.display().to_string(), true));
    v
}

/// The project a job's cwd lies in, for display. A stored project that is not the cwd's last part was chosen on purpose
/// (`--project`, or the script's project): kept. A folder under `~/opt` counts when it has a plan (`web::docs`).
pub fn project_now(ctx: &Ctx, cwd: Option<&str>, stored: Option<&str>) -> String {
    // fallback: an absent text reads as empty, as Python
    let p = cwd.unwrap_or("").replace('\\', "/");
    let p = p.trim_end_matches('/');
    // fallback: an absent text reads as empty, as Python
    let last = p.rsplit('/').next().unwrap_or("");
    if let Some(s) = stored.filter(|s| !s.is_empty() && *s != last) {
        return alias(ctx, s);
    }
    for (base, is_opt) in bases(ctx) {
        if let Some(rest) = p.strip_prefix(&format!("{base}/")) {
            // fallback: a split always yields a first piece; the default is never used
            let top = rest.split('/').next().unwrap_or("");
            // the shared folder of worktrees is no project: the stored one stands
            if top == ".worktrees" {
                continue;
            }
            if is_opt && !crate::web::docs::view::is_opt_project(&ctx.cfg, top) {
                continue;
            }
            // fallback: a name with no alias keeps itself, as Python
            return alias(ctx, top);
        }
    }
    // fallback: a name with no alias keeps itself, as Python
    alias(ctx, stored.filter(|s| !s.is_empty()).unwrap_or(last))
}

// ---------------------------------------------------------------- progress

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub done: Option<f64>,
    pub total: Option<f64>,
    pub frac: f64,
    pub label: String,
    pub at: f64,
}

/// Latest progress a job reported in its log: `PROGRESS 6/13 [label]` or `PROGRESS 46% [label]` (anywhere in the line), or a
/// tqdm bar, in the last 16 kB. None if the log has neither or does not exist.
pub fn log_progress(path: &str) -> Option<Progress> {
    use std::io::{Read, Seek, SeekFrom};
    static EXPLICIT: OnceLock<Regex> = OnceLock::new();
    static TQDM: OnceLock<Regex> = OnceLock::new();
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    let md = std::fs::metadata(path).ok()?;
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    let mut f = std::fs::File::open(path).ok()?;
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    f.seek(SeekFrom::Start(md.len().saturating_sub(16384))).ok()?;
    let mut b = Vec::new();
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    f.read_to_end(&mut b).ok()?;
    let data = String::from_utf8_lossy(&b).into_owned();
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    let explicit = re(&EXPLICIT, r"PROGRESS\s+(?:(\d+(?:\.\d+)?)\s*/\s*(\d+(?:\.\d+)?)|(\d+(?:\.\d+)?)\s*%)\s*(.*)");
    let tqdm = re(&TQDM, r"(\d+)%\|[^|\n]*\|\s*(\d+)/(\d+)");
    let lines: Vec<&str> = re(&SPLIT, r"[\r\n]+").split(&data).collect();
    for line in lines.iter().rev() {
        if let Some(m) = explicit.captures(line) {
            let label: String = m[4].trim().chars().take(80).collect();
            if let Some(d) = m.get(1) {
                let (done, total): (f64, f64) = (d.as_str().parse().expect("the pattern matched digits only"), m[2].parse().expect("the pattern matched digits only"));
                if total <= 0.0 {
                    continue;
                }
                return Some(Progress { done: Some(done), total: Some(total), frac: (done / total).min(1.0), label, at: mtime });
            }
            let pct: f64 = m[3].parse().expect("the pattern matched digits only");
            return Some(Progress { done: None, total: None, frac: (pct / 100.0).min(1.0), label, at: mtime });
        }
        if let Some(m) = tqdm.captures(line) {
            let (done, total): (f64, f64) = (m[2].parse().expect("the pattern matched digits only"), m[3].parse().expect("the pattern matched digits only"));
            if total > 0.0 {
                return Some(Progress { done: Some(done), total: Some(total), frac: (done / total).min(1.0), label: String::new(), at: mtime });
            }
        }
    }
    None
}

/// Seconds left in a job, or None. `steps` is `(time, frac, done)` at each change, starting with the first value seen.
pub fn time_left(elapsed: f64, pr: &Progress, steps: &[(f64, f64, Option<f64>)]) -> Option<f64> {
    let f = pr.frac;
    if steps.len() >= 3 && f < 1.0 {
        let d: Vec<f64> = steps.windows(2).map(|w| w[1].0 - w[0].0).collect();
        let d = &d[d.len().saturating_sub(5)..];
        let df = (steps[steps.len() - 1].1 - steps[steps.len() - 1 - d.len()].1) / d.len() as f64;
        if df > 0.0 {
            return Some((d.iter().sum::<f64>() / d.len() as f64 * (1.0 - f) / df).round_ties_even());
        }
    }
    if pr.done.is_none() && (0.02..1.0).contains(&f) && elapsed > 60.0 {
        return Some((elapsed * (1.0 - f) / f).round_ties_even());
    }
    None
}

type Steps = Vec<(f64, f64, Option<f64>)>;

/// The steps stored in a progress file. A missing file is empty. A damaged file (SCHEMA.md convention 3, and Python's
/// `except (OSError, ValueError)`) is read as empty too, and logged once per file with the file named.
fn read_steps(path: &std::path::Path) -> Res<Steps> {
    match std::fs::read_to_string(path) {
        Ok(t) => match serde_json::from_str::<Vec<Vec<Value>>>(&t) {
            Ok(rows) => Ok(rows
                .into_iter()
                // fallback: an absent figure counts as 0, as Python
                .map(|r| (r.first().and_then(Value::as_f64).unwrap_or(0.0), r.get(1).and_then(Value::as_f64).unwrap_or(0.0), r.get(2).and_then(Value::as_f64)))
                .collect()),
            Err(e) => {
                crate::core::fallback::used_once(&path.display().to_string(), "damaged progress file", format!("{}: not a list of steps: {e}", path.display()), "no steps");
                Ok(vec![])
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(Error::io("read", path, e).into()),
    }
}

/// Times at which the job's progress changed, kept in `state/progress` so a restart does not lose them.
fn steps_of(ctx: &Ctx, j: &JobRecord, pr: &Progress) -> Res<Steps> {
    let path = ctx.state.progress_path(j.id());
    let mut st = read_steps(&path)?;
    let key = ((pr.frac * 1e6).round_ties_even() / 1e6, pr.done);
    // the preview server shows the steps kept so far and keeps none of its own
    if st.last().is_none_or(|l| (l.1, l.2) != key) && j.state() == "running" && !crate::core::state::is_shadow() {
        // a paused job's progress does not move; a resume is not a step
        st.push(((when::now() * 10.0).round_ties_even() / 10.0, key.0, key.1));
        crate::core::state::create_dir_all(&ctx.state.progress_dir())?;
        let rows: Vec<Value> = st.iter().map(|s| json!([s.0, s.1, s.2])).collect();
        let text = serde_json::to_string(&rows).expect("json");
        crate::core::state::write_atomic(&path, text.as_bytes(), crate::core::state::Mode::Default)?;
    }
    Ok(st)
}

/// Python's `format(x, "g")`.
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let s = format!("{:.5e}", x);
    let (mant, e) = s.split_once('e').expect("exponent");
    let e: i32 = e.parse().expect("int exponent");
    if (-4..6).contains(&e) {
        let digits = (5 - e).max(0) as usize;
        let t = format!("{x:.digits$}");
        if t.contains('.') {
            t.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            t
        }
    } else {
        let m = if mant.contains('.') { mant.trim_end_matches('0').trim_end_matches('.') } else { mant };
        format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
    }
}

/// The "may be stuck" text of a running job whose stall mark is not hidden by output after it; None otherwise.
pub fn stall_note(j: &JobRecord, now: f64) -> Option<String> {
    if j.state() != "running" {
        return None;
    }
    let st = j.get("stalled").filter(|v| v.is_number()).and_then(Value::as_f64).filter(|x| *x != 0.0)?;
    let log = j.str("log")?;
    // fallback: a log or /proc file that is gone or unreadable gives no reading, as Python returns None
    let mtime = std::fs::metadata(log).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    if mtime > st {
        return None;
    }
    Some(format!("May be stuck: no output for {} min", (((now - st) / 60.0).round_ties_even() as i64).max(1)))
}

/// The warning line of a running job (its card and `job ls`): what the memory guard says when it cannot help with the job
/// or leaves it as the one job at the hard floor, else [`stall_note`]. `job wait` asks `stall_note` alone: a job at the floor is not a stuck one.
pub fn warn_note(j: &JobRecord, now: f64) -> Option<String> {
    let guard = [j.str("stuck_note"), j.str("floor_note")].into_iter().find_map(|n| n.filter(|n| !n.is_empty() && j.state() == "running"));
    // fallback: with nothing from the guard the stall mark is asked
    guard.map(str::to_string).or_else(|| stall_note(j, now))
}

// ---------------------------------------------------------------- machine

#[derive(Debug, Clone)]
pub struct Gpu {
    pub name: String,
    pub util: i64,
    pub mem_used: u64,
    pub mem_total: u64,
    pub temp: Option<f64>,
    pub fan: Option<f64>,
    pub power: Option<f64>,
    pub power_limit: Option<f64>,
    pub throttle: Vec<&'static str>,
}

/// How long after the last good reading it still stands in while `nvidia-smi` fails.
const GPU_STALE_S: f64 = 30.0;
/// After a failed `nvidia-smi` (it can stall for seconds under WSL) the next try waits this long.
const GPU_RETRY_S: f64 = 10.0;

/// The GPU as a status shows it.
#[derive(Debug, Clone)]
pub struct GpuReading {
    /// None: no `nvidia-smi`, or `error` says why there is no reading.
    pub gpu: Option<Gpu>,
    /// Age in seconds of `gpu` when it is the last good reading, reused.
    pub stale_s: Option<f64>,
    pub error: Option<String>,
}

/// The GPU readings kept between two statuses.
#[derive(Default)]
pub struct GpuCache {
    good: Option<(f64, Gpu)>,
    /// When the last read failed and why.
    failed: Option<(f64, String)>,
}

impl GpuCache {
    /// Never an error: a slow or failing `nvidia-smi` must not take the whole status down.
    pub fn read(&mut self, now: f64) -> GpuReading {
        self.read_with(now, gpu_info)
    }

    fn read_with(&mut self, now: f64, run: impl FnOnce() -> Res<Option<Gpu>>) -> GpuReading {
        let why = match &self.failed {
            Some((t, why)) if now - t < GPU_RETRY_S => why.clone(),
            _ => match run() {
                Ok(gpu) => {
                    self.failed = None;
                    self.good = gpu.clone().map(|g| (now, g));
                    return GpuReading { gpu, stale_s: None, error: None };
                }
                Err(e) => {
                    let why = crate::cli::ctx::describe(&e);
                    // fallback: the last good reading for 30 s, then none with the cause shown
                    crate::core::fallback::used("gpu reading", &why, "the last good reading for up to 30 s, then none");
                    self.failed = Some((now, why.clone()));
                    why
                }
            },
        };
        match &self.good {
            Some((t, g)) if now - t <= GPU_STALE_S => GpuReading { gpu: Some(g.clone()), stale_s: Some(round_to(now - t, 1)), error: None },
            _ => GpuReading { gpu: None, stale_s: None, error: Some(why) },
        }
    }
}

/// One reading of the GPU from `nvidia-smi`. No `nvidia-smi` on the machine means no GPU (None); one that fails is an error.
pub fn gpu_info() -> Res<Option<Gpu>> {
    let o = match proc::run(
        Command::new(crate::run::gpu::smi()).args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,fan.speed,power.draw,power.limit,clocks_throttle_reasons.active",
            "--format=csv,noheader,nounits",
        ]),
        Some(Duration::from_secs(4)),
    ) {
        Ok(o) => o,
        Err(Error::Other(m)) if m.contains("No such file") => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !o.succeeded() {
        return Err(Error::Other(format!("nvidia-smi failed: {}", o.stderr.trim())).into());
    }
    parse_gpu(&o.stdout).map(Some)
}

pub fn parse_gpu(text: &str) -> Res<Gpu> {
    let line = text.lines().next().ok_or_else(|| Error::Other("nvidia-smi printed nothing".into()))?;
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    if f.len() < 9 {
        return Err(Error::Other(format!("nvidia-smi: unexpected line {line:?}")).into());
    }
    let bad = |what: &str| Error::Other(format!("nvidia-smi: bad {what} in {line:?}"));
    // fallback: a field that does not parse is None, as Python
    let num = |x: &str| x.parse::<f64>().ok();
    // fallback: a mask that does not parse counts as 0 flags, as Python
    let bits = i64::from_str_radix(f[8].trim_start_matches("0x"), 16).unwrap_or(0);
    let throttle: Vec<&'static str> = [(0x40, "hardware thermal"), (0x20, "software thermal"), (0x08, "hardware slowdown"), (0x80, "power brake"), (0x04, "power cap")]
        .iter()
        .filter(|(b, _)| bits & b != 0)
        .map(|(_, w)| *w)
        .collect();
    Ok(Gpu {
        name: f[0].to_string(),
        util: f[1].parse().map_err(|_| bad("utilization"))?,
        mem_used: f[2].parse::<u64>().map_err(|_| bad("memory.used"))? << 20,
        mem_total: f[3].parse::<u64>().map_err(|_| bad("memory.total"))? << 20,
        temp: num(f[4]),
        fan: num(f[5]),
        power: num(f[6]),
        power_limit: num(f[7]),
        throttle,
    })
}

#[derive(Debug, Clone)]
pub struct Machine {
    pub ncpu: usize,
    pub load: [f64; 3],
    pub cpu_busy: f64,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub swap_used: u64,
    pub swap_free: u64,
    pub swap_total: u64,
    pub gpu: Option<Gpu>,
    pub gpu_stale_s: Option<f64>,
    pub gpu_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProjectRow {
    pub project: String,
    pub jobs: u64,
    pub queued: u64,
    pub paused: u64,
    pub cpu_now: i64,
    pub mem: u64,
    pub unmanaged_cpu: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Unmanaged {
    pub pid: u32,
    pub cpu_now: i64,
    pub rss: u64,
    pub project: Option<String>,
    pub cmd: String,
}

pub struct Status {
    pub t: f64,
    pub machine: Machine,
    pub jobs: Vec<JobRecord>,
    /// Runs that a shown live or held job waits for, through any chain, and that are not in `jobs` (ended long ago).
    pub refs: Vec<JobRecord>,
    pub gpu_queue: Vec<String>,
    pub projects: Vec<ProjectRow>,
    pub unmanaged: Vec<Unmanaged>,
    pub bad_records: usize,
    /// `(file name, cause)` of each unreadable record file.
    pub bad_files: Vec<(String, String)>,
    /// What the two readings gave, for the server to hand on (`cores`).
    pub rates: Rates,
}

struct Take {
    at: Instant,
    jobs: Vec<JobRecord>,
    /// Records that ended too long ago to be listed: shared with the cache, read only when a chain names one.
    old: Vec<Arc<JobRecord>>,
    cg: HashMap<String, JobStats>,
    procs: HashMap<u32, (u64, u64)>,
    cpu: (u64, u64),
    bad: usize,
    bad_files: Vec<(String, String)>,
}

#[cfg(target_os = "linux")]
fn read(p: &str) -> Res<String> {
    std::fs::read_to_string(p).map_err(|e| Error::io("read", std::path::Path::new(p), e).into())
}

/// `(all ticks, idle ticks)` of the machine since boot (macOS: `host_statistics`).
#[cfg(not(target_os = "linux"))]
fn cpu_ticks() -> Res<(u64, u64)> {
    let mut info = libc::host_cpu_load_info { cpu_ticks: [0; libc::CPU_STATE_MAX as usize] };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: host_statistics fills `info` (HOST_CPU_LOAD_INFO_COUNT integers) for the host port of this process
    #[allow(deprecated)] // libc marks mach_host_self deprecated in favour of the mach2 crate; one call here is not worth a new dependency
    let rc = unsafe { libc::host_statistics(libc::mach_host_self(), libc::HOST_CPU_LOAD_INFO, std::ptr::addr_of_mut!(info).cast(), &mut count) };
    if rc != 0 {
        return Err(Error::Other(format!("host_statistics(HOST_CPU_LOAD_INFO) failed with {rc}")).into());
    }
    Ok((info.cpu_ticks.iter().map(|t| u64::from(*t)).sum(), u64::from(info.cpu_ticks[libc::CPU_STATE_IDLE as usize])))
}

#[cfg(target_os = "linux")]
fn cpu_ticks() -> Res<(u64, u64)> {
    let t = read("/proc/stat")?;
    // fallback: an absent text reads as empty, as Python
    let first = t.lines().next().unwrap_or("");
    let v: Vec<u64> = first
        .split_whitespace()
        .skip(1)
        .map(|x| x.parse::<u64>().map_err(|e| Error::Other(format!("/proc/stat: {x:?} is not a number: {e}"))))
        .collect::<std::result::Result<_, _>>()?;
    if v.len() < 4 {
        return Err(Error::Other(format!("/proc/stat: unexpected first line {first:?}")).into());
    }
    // fallback: an absent figure counts as 0, as Python
    Ok((v.iter().sum(), v[3] + v.get(4).copied().unwrap_or(0)))
}

/// `(mem_total, mem_avail, swap_total, swap_free, [load 1, 5, 15 min])`, from `/proc` on Linux.
#[cfg(target_os = "linux")]
fn mem_and_load() -> Res<(u64, u64, u64, u64, Vec<f64>)> {
    let mi = platform::parse_meminfo(&read("/proc/meminfo")?)?;
    let mget = |k: &str| mi.get(k).copied().ok_or_else(|| Error::Other(format!("/proc/meminfo has no {k}")));
    let la = read("/proc/loadavg")?;
    let lv: Vec<f64> = la
        .split_whitespace()
        .take(3)
        .map(|x| x.parse::<f64>().map_err(|e| Error::Other(format!("/proc/loadavg: {x:?} is not a number: {e}"))))
        .collect::<std::result::Result<_, _>>()?;
    if lv.len() < 3 {
        return Err(Error::Other(format!("/proc/loadavg: unexpected text {la:?}")).into());
    }
    Ok((mget("MemTotal")?, mget("MemAvailable")?, mget("SwapTotal")?, mget("SwapFree")?, lv))
}

/// The same on macOS: `vm_stat` and `hw.memsize` (see `platform`), `vm.swapusage`, `getloadavg`.
#[cfg(not(target_os = "linux"))]
fn mem_and_load() -> Res<(u64, u64, u64, u64, Vec<f64>)> {
    let (avail, total) = platform::mem_avail_total()?;
    let (swap_total, swap_free) = platform::swap_total_free()?;
    let mut lv = [0.0f64; 3];
    // SAFETY: getloadavg writes at most 3 doubles into the array
    if unsafe { libc::getloadavg(lv.as_mut_ptr(), 3) } != 3 {
        return Err(Error::Other("getloadavg gave fewer than 3 averages".into()).into());
    }
    Ok((total, avail, swap_total, swap_free, lv.to_vec()))
}

/// `pid -> (cpu ticks, resident bytes)` for every process, from the process table of the Posix back-end (`ps`; no `/proc` on macOS).
#[cfg(not(target_os = "linux"))]
fn scan_procs() -> Res<HashMap<u32, (u64, u64)>> {
    let clk = rustix::param::clock_ticks_per_second() as f64;
    let all = crate::run::ptable::snapshot()?;
    Ok(all.iter().map(|p| (u32::try_from(p.pid).expect("a pid is positive"), ((p.cpu_usec as f64 / 1e6 * clk) as u64, p.rss))).collect())
}

/// `pid -> (utime + stime ticks, resident bytes)` for every readable process.
#[cfg(target_os = "linux")]
fn scan_procs() -> Res<HashMap<u32, (u64, u64)>> {
    let page = rustix::param::page_size() as u64;
    let mut out = HashMap::new();
    let proc = std::path::Path::new("/proc");
    for e in std::fs::read_dir(proc).map_err(|e| Error::io("read_dir", proc, e))? {
        let e = e.map_err(|e| Error::io("read_dir", proc, e))?;
        // not a process folder (`cpuinfo`, `self`, ...)
        // fallback: a folder under /proc whose name is not a number is not a process
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let stat = std::path::PathBuf::from(format!("/proc/{pid}/stat"));
        let Some(s) = crate::core::fallback::gone(std::fs::read_to_string(&stat), "process table", &stat) else { continue };
        let bad = || Error::Other(format!("{}: unexpected format: {s:?}", stat.display()));
        let i = s.rfind(')').ok_or_else(bad)?;
        let rest: Vec<&str> = s[i + 2..].split_whitespace().collect();
        let field = |k: usize| rest.get(k).ok_or_else(bad)?.parse::<u64>().map_err(|_| bad());
        out.insert(pid, (field(11)? + field(12)?, field(21)? * page));
    }
    Ok(out)
}

/// The job records of one sample, reconciled or not, with what could not be read.
struct Listing {
    jobs: Vec<JobRecord>,
    old: Vec<Arc<JobRecord>>,
    bad: usize,
    bad_files: Vec<(String, String)>,
}

fn listing(ctx: &Ctx, be: &dyn Backend, do_reconcile: bool, cache: &mut dyn JobScan, now: f64) -> Res<Listing> {
    let scan = cache.scan_for_status(&ctx.state)?;
    let (mut jobs, mut old) = (Vec::new(), Vec::new());
    for r in scan.jobs {
        if r.is_live() || r.state() == "held" || ended_recently(&r, now) {
            jobs.push(JobRecord::clone(&r));
        } else {
            old.push(r);
        }
    }
    if do_reconcile {
        reconcile(&ctx.state, be, &mut jobs)?;
    }
    let (mut bad, mut bad_files) = (scan.bad_records, scan.bad_files);
    if do_reconcile {
        for (file, cause) in be.damaged()? {
            bad += 1;
            bad_files.push((file, cause));
        }
    }
    Ok(Listing { jobs, old, bad, bad_files })
}

/// The live readings of a listing's jobs, the processes and the CPU, all taken now.
fn readings(be: &dyn Backend, list: Listing) -> Res<Take> {
    let at = Instant::now();
    let Listing { jobs, old, bad, bad_files } = list;
    let mut cg = HashMap::new();
    for j in &jobs {
        if matches!(j.state(), "running" | "paused") && j.str("cgroup").is_some_and(|c| !c.is_empty()) {
            if let Some(mut s) = be.stats(j) {
                if j.state() != "running" {
                    s.runnable = None;
                }
                cg.insert(j.id().to_string(), s);
            }
        }
    }
    Ok(Take { at, jobs, old, cg, procs: scan_procs()?, cpu: cpu_ticks()?, bad, bad_files })
}

fn round_to(x: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (x * m).round_ties_even() / m
}

/// The time between the two readings of a status.
const SAMPLE_WINDOW: Duration = Duration::from_millis(600);

/// Do `work`, expected to take `lead`, inside the sampling window that is `gone()` old, and return once the window has passed.
/// The work starts `lead` before the window's end, so what it reads is as new as it can be without making the window longer.
fn in_window<T>(gone: impl Fn() -> Duration, sleep: impl Fn(Duration), lead: Duration, work: impl FnOnce() -> T) -> T {
    sleep(SAMPLE_WINDOW.saturating_sub(lead).saturating_sub(gone()));
    let out = work();
    sleep(SAMPLE_WINDOW.saturating_sub(gone()));
    out
}

/// A scoped thread's result; its panic carries on in the caller as itself, so it reads as the same error as on one thread.
fn joined<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
    match h.join() {
        Ok(v) => v,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Take two samples 0.6 s apart and work out what every job and the machine are doing right now.
pub fn status(ctx: &Ctx) -> Res<Status> {
    status_with(ctx, &mut JobCache::new(), Some(&mut GpuCache::default()))
}

/// The status `job ls` prints: with the server's rates where it has fresh ones, and no GPU figure, so `nvidia-smi`
/// (0.2 s under WSL) is not run.
pub fn status_for_listing(ctx: &Ctx) -> Res<Status> {
    sampled(ctx, &mut JobCache::new(), None, cores::allowed()?, &when::now)
}

/// The status `job top` prints: as [`status_for_listing`], with the GPU read here.
pub fn status_for_top(ctx: &Ctx) -> Res<Status> {
    sampled(ctx, &mut JobCache::new(), Some(&mut GpuCache::default()), cores::allowed()?, &when::now)
}

/// [`status`] with a job cache that outlives the call: the server keeps one, so a record caught half-written between two samples
/// is shown from its last good copy, and the GPU's last good reading outlasts a slow `nvidia-smi`.
pub fn status_with(ctx: &Ctx, cache: &mut dyn JobScan, gpu: Option<&mut GpuCache>) -> Res<Status> {
    sampled(ctx, cache, gpu, false, &when::now)
}

/// The readings of one status, and its rates from the server (`ask`) or from a second reading 0.6 s later.
/// Without a `gpu` cache the GPU is not read, and the machine's `gpu_error` says so.
/// `clock` dates the records (which ended ones are recent, how long each ran); a test passes its own.
fn sampled(ctx: &Ctx, cache: &mut dyn JobScan, gpu: Option<&mut GpuCache>, ask: bool, clock: &dyn Fn() -> f64) -> Res<Status> {
    let be = ctx.be()?;
    let (cur, rates, reading) = std::thread::scope(|s| -> Res<(Take, Rates, Option<GpuReading>)> {
        let asked = ask.then(|| cores::ask(ctx));
        // a command that asks the server may have no window, so its `nvidia-smi` starts at once
        let (late, early) = match gpu {
            Some(g) if ask => (None, Some(s.spawn(move || g.read(when::now())))),
            g => (g, None),
        };
        // the preview server marks no job lost: it writes nothing
        let began = Instant::now();
        let list = listing(ctx, be, !crate::core::state::is_shadow(), cache, clock())?;
        // the second listing reads no more than this one did, so it is started this long before the window ends
        let lead = began.elapsed();
        // taken before the server's answer is waited for, so that a late answer costs the window nothing
        let first = readings(be, list)?;
        if let Some(rates) = asked.and_then(|a| a.wait(ctx.state.dir())) {
            return Ok((first, rates, early.map(joined)));
        }
        // the second listing and `nvidia-smi` run while the window passes, not before or after it
        let late = late.map(|g| s.spawn(move || g.read(when::now())));
        let list = in_window(|| first.at.elapsed(), std::thread::sleep, lead, || listing(ctx, be, false, cache, clock()));
        let cur = readings(be, list?)?;
        let rates = measure(ctx, &first, &cur)?;
        Ok((cur, rates, early.or(late).map(joined)))
    })?;
    assemble(ctx, cur, rates, reading, clock())
}

/// What two readings say about each job, the processes outside the jobs and the machine's CPU: the only place that
/// divides a difference of readings by the time between them.
fn measure(ctx: &Ctx, first: &Take, cur: &Take) -> Res<Rates> {
    let dt = cur.at.duration_since(first.at).as_secs_f64().max(1e-3);
    let ncpu = platform::ncpu()?;
    let mut jobs = BTreeMap::new();
    for j in &cur.jobs {
        let Some(s) = cur.cg.get(j.id()) else { continue };
        let p = first.cg.get(j.id());
        let mut r = JobRates { cpu_now: p.map(|p| CorePct(((s.cpu_usec as f64 - p.cpu_usec as f64) / 1e6 / dt * 100.0).round_ties_even() as i64)), ..JobRates::default() };
        if let (Some(a), Some(b)) = (s.io, p.and_then(|p| p.io)) {
            r.io_read = Some(((a.0 as f64 - b.0 as f64) / dt).round_ties_even().max(0.0) as i64);
            r.io_write = Some(((a.1 as f64 - b.1 as f64) / dt).round_ties_even().max(0.0) as i64);
        }
        // oversubscription: ready-to-run threads well above the allowance
        if let Some(n) = s.runnable {
            let seen: Vec<f64> = p.and_then(|p| p.runnable).into_iter().chain([n]).map(|x| x as f64).collect();
            let avg = seen.iter().sum::<f64>() / seen.len() as f64;
            // fallback: a job with no thread count uses the CPU count, as Python
            let thr = j.f64("threads").filter(|t| *t != 0.0).unwrap_or(ncpu as f64);
            r.runnable = Some(avg.round_ties_even() as i64);
            r.oversub = seen.len() >= 2 && avg > (2.0 * thr).max(thr + 8.0);
        }
        jobs.insert(j.id().to_string(), r);
    }
    // unmanaged heavy processes: anything burning CPU outside the jobs slice
    let clk = rustix::param::clock_ticks_per_second() as f64;
    let jobs_cg = format!("/{}/", jobs_slice_name(ctx));
    let mut unmanaged: Vec<Unmanaged> = Vec::new();
    for (pid, (ticks, rss)) in &cur.procs {
        let Some(prev) = first.procs.get(pid) else { continue };
        let pct = (ticks.saturating_sub(prev.0)) as f64 / clk / dt * 100.0;
        if pct < 40.0 || *pid == std::process::id() {
            continue;
        }
        if let Some((managed, cmd, project)) = proc_detail(ctx, *pid, &jobs_cg) {
            if !managed {
                unmanaged.push(Unmanaged { pid: *pid, cpu_now: pct.round_ties_even() as i64, rss: *rss, project, cmd: cmd.chars().take(200).collect() });
            }
        }
    }
    unmanaged.sort_by_key(|u| std::cmp::Reverse(u.cpu_now));
    let (t1, i1) = first.cpu;
    let (t2, i2) = cur.cpu;
    let cpu_busy = 100.0 * (1.0 - (i2.saturating_sub(i1)) as f64 / (t2.saturating_sub(t1)).max(1) as f64);
    Ok(Rates { jobs, unmanaged, cpu_busy })
}

/// Whether an ended record is recent enough to be listed.
fn ended_recently(j: &JobRecord, now: f64) -> bool {
    // fallback: a job with no such time counts as now, as Python
    now - j.f64("ended").filter(|x| *x != 0.0).unwrap_or(now) < RECENT_S
}

/// How long the job has been paused so far: it does not count as time the job ran.
pub fn paused_seconds(j: &JobRecord, now: f64) -> f64 {
    // fallback: an absent figure counts as 0, as Python
    j.f64("paused_sec").unwrap_or(0.0) + if j.state() == "paused" { j.f64("paused_at").filter(|x| *x != 0.0).map(|a| now - a).unwrap_or(0.0) } else { 0.0 }
}

/// The fields a status adds to a record from the record alone (no reading of the system).
fn decorate(j: &mut JobRecord, now: f64) {
    j.remove("env_file");
    if j.bool("name_set") != Some(true) && j.str("cmd").is_some_and(|c| !c.is_empty()) {
        let n = job_name(j.str("cmd").expect("checked"));
        j.set("name", n);
    }
    let paused = paused_seconds(j, now);
    if j.state() == "held" {
        j.set("elapsed", Value::Null);
    } else {
        // fallback: a job with no such time counts as now, as Python
        let end = j.f64("ended").filter(|x| *x != 0.0).unwrap_or(now);
        // fallback: a job with no such time counts as now, as Python
        let start = j.f64("started").filter(|x| *x != 0.0).or_else(|| j.f64("submitted").filter(|x| *x != 0.0)).unwrap_or(now);
        j.set("elapsed", (end - start - paused).round_ties_even() as i64);
    }
    let fk = fail_kind(j.state(), j.str("note"), j.get("exit"), j.str("cmd"), j.bool("check") == Some(true), j.get(crate::core::exit_cause::KEY).is_some());
    // fallback: an unmeasured value is shown as null, as Python None
    j.set("fail_kind", fk.map(Value::from).unwrap_or(Value::Null));
    j.set("has_ended", j.has_ended_value());
}

/// The cluster node a record runs on, as its `node` field.
fn set_node(ctx: &Ctx, j: &mut JobRecord) {
    let on = j.str("on").filter(|o| !o.is_empty()).map(String::from);
    // fallback: older records and hand-built ssh runs have no `on`; the machine is read from the ssh command, as Python's Map does
    let node = on.or_else(|| j.str("cmd").and_then(|c| super::cluster::job_node(c, &ctx.cfg.cluster_nodes)).map(String::from));
    // fallback: a job that runs on no cluster node has node null, as Python None
    j.set("node", node.map(Value::from).unwrap_or(Value::Null));
}

/// The status of the readings `cur` with the rates `rates`.
fn assemble(ctx: &Ctx, cur: Take, rates: Rates, reading: Option<GpuReading>, now: f64) -> Res<Status> {
    let ncpu = platform::ncpu()?;
    let mut jobs = cur.jobs;
    for j in jobs.iter_mut() {
        let id = j.id().to_string();
        if let Some(s) = cur.cg.get(&id) {
            let r = rates.jobs.get(&id);
            // fallback: a job with no second reading shows null, as Python None
            j.set("cpu_now", r.and_then(|r| r.cpu_now).map(|c| Value::from(c.0)).unwrap_or(Value::Null));
            // fallback: an unmeasured value is shown as null, as Python None
            j.set("mem_now", s.mem.map(Value::from).unwrap_or(Value::Null));
            // fallback: an unmeasured value is shown as null, as Python None
            j.set("pids", s.pids.map(Value::from).unwrap_or(Value::Null));
            // fallback: an unmeasured value is shown as null, as Python None
            j.set("mem_peak", s.mem_peak.map(Value::from).unwrap_or(Value::Null));
            if let Some((read, write)) = r.and_then(|r| r.io_read.zip(r.io_write)) {
                j.set("io_read", read);
                j.set("io_write", write);
            }
            j.set("cpu_sec", round_to(s.cpu_usec as f64 / 1e6, 1));
            if let Some(r) = r {
                if let Some(n) = r.runnable {
                    j.set("runnable", n);
                }
                if r.oversub {
                    j.set("oversub", true);
                }
            }
        }
        decorate(j, now);
        if matches!(lane_of(j.state()), Some(Lane::Running | Lane::Paused)) {
            if let Some(log) = j.str("log").filter(|l| !l.is_empty()).map(String::from) {
                if let Some(pr) = log_progress(&log) {
                    let steps = steps_of(ctx, j, &pr)?;
                    // fallback: an absent figure counts as 0, as Python
                    let elapsed = j.f64("elapsed").unwrap_or(0.0);
                    let left = time_left(elapsed, &pr, &steps);
                    let mut m = Map::new();
                    // fallback: an unmeasured value is shown as null, as Python None
                    m.insert("done".into(), pr.done.map(Value::from).unwrap_or(Value::Null));
                    // fallback: an unmeasured value is shown as null, as Python None
                    m.insert("total".into(), pr.total.map(Value::from).unwrap_or(Value::Null));
                    m.insert("frac".into(), json!(pr.frac));
                    m.insert("label".into(), json!(pr.label));
                    m.insert("at".into(), json!(pr.at));
                    // fallback: an unmeasured value is shown as null, as Python None
                    m.insert("left".into(), left.map(Value::from).unwrap_or(Value::Null));
                    // the times progress moved, for the page's time-left marks (the last 80)
                    let last: Vec<Value> = steps[steps.len().saturating_sub(80)..].iter().map(|s| json!([s.0, s.1, s.2])).collect();
                    m.insert("steps".into(), Value::Array(last));
                    j.set("progress", Value::Object(m));
                }
            }
        }
    }
    // a cluster job belongs to its node's column on the Map, not to this PC's gauges (job.py 12846);
    // a job run with `job run --on MACHINE` names its machine in its record, which wins
    for j in jobs.iter_mut() {
        set_node(ctx, j);
    }
    for (jid, n) in super::cluster::node_queue_order(&jobs, &ctx.cfg.cluster_nodes) {
        let j = jobs.iter_mut().find(|j| j.id() == jid).expect("an id from the list");
        j.set("node_place", n);
    }
    // jobs shown: live and held ones, then the last 30 that ended in the last 24 h
    let keep: Vec<&JobRecord> = jobs.iter().filter(|j| j.is_live() || j.state() == "held" || ended_recently(j, now)).collect();
    let mut shown: Vec<JobRecord> = keep.iter().filter(|j| j.is_live() || j.state() == "held").map(|j| (*j).clone()).collect();
    let ended: Vec<&JobRecord> = keep.iter().filter(|j| !j.is_live() && j.state() != "held").copied().collect();
    shown.extend(ended[ended.len().saturating_sub(30)..].iter().map(|j| (*j).clone()));
    for j in shown.iter_mut() {
        let now_p = project_now(ctx, j.str("cwd"), j.str("project"));
        if Some(now_p.as_str()) != j.str("project") {
            // fallback: an unmeasured value is shown as null, as Python None
            let old = j.get("project").cloned().unwrap_or(Value::Null);
            j.set("project_rec", old);
            j.set("project", now_p);
        }
    }
    // borrowed: a copy of every record ever kept is work for the few a chain asks for
    let by_id: HashMap<&str, &JobRecord> = jobs.iter().map(|j| (j.id(), j)).collect();
    let old_by_id: HashMap<&str, &JobRecord> = cur.old.iter().map(|j| (j.id(), &**j)).collect();
    let disk = disk_getter(ctx);
    // a long-ended record gets its status fields only here, when a chain names it
    let long_ended = |id: &str| {
        old_by_id.get(id).map(|j| {
            let mut j = (*j).clone();
            decorate(&mut j, now);
            set_node(ctx, &mut j);
            j
        })
    };
    let get = |id: &str| by_id.get(id).map(|j| (*j).clone()).or_else(|| long_ended(id)).or_else(|| disk(id));
    for j in shown.iter_mut() {
        if j.state() == "held" {
            // fallback: an unmeasured value is shown as null, as Python None
            j.set("dead_dep", dead_dep(j, &get).map(Value::from).unwrap_or(Value::Null));
            j.set("needs_ok", super::held::needs_ok(j));
        }
    }
    let mut refs: Vec<JobRecord> = Vec::new();
    let mut seen: std::collections::HashSet<String> = shown.iter().map(|j| j.id().to_string()).collect();
    let mut todo: Vec<String> = shown.iter().filter(|j| j.is_live() || matches!(j.state(), "held" | "skipped")).flat_map(super::held::after_of).collect();
    while let Some(id) = todo.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        // a record that is gone has no entry: the page says so on its row
        if let Some(mut j) = get(&id) {
            todo.extend(super::held::after_of(&j));
            let now_p = project_now(ctx, j.str("cwd"), j.str("project"));
            j.set("project", now_p);
            if j.state() == "held" {
                // fallback: an unmeasured value is shown as null, as Python None
                j.set("dead_dep", dead_dep(&j, &get).map(Value::from).unwrap_or(Value::Null));
                j.set("needs_ok", super::held::needs_ok(&j));
            }
            refs.push(j);
        }
    }
    refs.sort_by(|a, b| a.id().cmp(b.id()));
    let mut unmanaged = rates.unmanaged.clone();
    let (mem_total, mem_avail, swap_total, swap_free, lv) = mem_and_load()?;
    let GpuReading { gpu, stale_s: gpu_stale_s, error: gpu_error } =
        // fallback: a caller that asked for no reading gets none, and the reason why
        reading.unwrap_or_else(|| GpuReading { gpu: None, stale_s: None, error: Some("not read: this command shows no GPU".into()) });
    let machine = Machine {
        ncpu,
        load: [round_to(lv[0], 2), round_to(lv[1], 2), round_to(lv[2], 2)],
        cpu_busy: round_to(rates.cpu_busy, 1),
        mem_total,
        mem_avail,
        swap_used: swap_total.saturating_sub(swap_free),
        swap_free,
        swap_total,
        gpu,
        gpu_stale_s,
        gpu_error,
    };
    // projects: per-project sums of the live jobs, plus the unmanaged load
    let mut projects: Vec<ProjectRow> = Vec::new();
    let row = |name: &str, projects: &mut Vec<ProjectRow>| -> usize {
        if let Some(i) = projects.iter().position(|p| p.project == name) {
            return i;
        }
        projects.push(ProjectRow { project: name.to_string(), jobs: 0, queued: 0, paused: 0, cpu_now: 0, mem: 0, unmanaged_cpu: 0 });
        projects.len() - 1
    };
    for j in shown.iter().filter(|j| j.is_live()) {
        // fallback: an absent text reads as empty, as Python
        let i = row(j.str("project").unwrap_or(""), &mut projects);
        let p = &mut projects[i];
        p.jobs += (lane_of(j.state()) == Some(Lane::Running)) as u64;
        p.paused += (lane_of(j.state()) == Some(Lane::Paused)) as u64;
        p.queued += (lane_of(j.state()) == Some(Lane::Queued)) as u64;
        // fallback: an absent figure counts as 0, as Python
        p.cpu_now += j.i64("cpu_now").unwrap_or(0);
        // fallback: an absent figure counts as 0, as Python
        p.mem += j.f64("mem_now").unwrap_or(0.0) as u64;
    }
    for u in &unmanaged {
        // fallback: a process with no project is listed as (other), as Python
        let i = row(u.project.as_deref().unwrap_or("(other)"), &mut projects);
        projects[i].unmanaged_cpu += u.cpu_now;
    }
    projects.sort_by_key(|p| std::cmp::Reverse(p.cpu_now + p.unmanaged_cpu));
    let gpu_queue: Vec<String> = jobs.iter().filter(|j| j.bool("gpu") == Some(true) && matches!(j.state(), "starting" | "queued")).map(|j| j.id().to_string()).collect();
    unmanaged.truncate(12);
    // last, after all that reads the real command: the views show an --on job's own words, and its script under `on_script`
    for j in shown.iter_mut().chain(refs.iter_mut()) {
        if let Some(script) = show_on(j) {
            j.set("on_script", script);
        }
    }
    Ok(Status { t: now, machine, jobs: shown, refs, gpu_queue, projects, unmanaged, bad_records: cur.bad, bad_files: cur.bad_files, rates })
}

pub(crate) fn jobs_slice_name(ctx: &Ctx) -> &'static str {
    if ctx.test_units {
        super::ctx::TEST_JOBS_SLICE
    } else {
        "jobs.slice"
    }
}

/// `(managed, command line, project)` of a process; None if it is gone.
#[cfg(not(target_os = "linux"))]
pub(crate) fn proc_detail(_ctx: &Ctx, pid: u32, _jobs_cg: &str) -> Option<(bool, String, Option<String>)> {
    // macOS: no cgroups, so no process counts as managed, and no working folder is read; the project comes from the command line
    let cmd = match crate::run::ptable::cmdline(i32::try_from(pid).expect("a pid fits an i32")) {
        Ok(Some(argv)) => argv.join(" "),
        Ok(None) => return None,
        Err(e) => {
            crate::core::fallback::used("process detail", format!("pid {pid}: {e}"), "the process left out of the unmanaged list");
            return None;
        }
    };
    static R: OnceLock<Regex> = OnceLock::new();
    let project = re(&R, r"/Code/([^/\s]+)/").captures(&cmd).map(|m| m[1].to_string());
    Some((false, cmd, project))
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_detail(ctx: &Ctx, pid: u32, jobs_cg: &str) -> Option<(bool, String, Option<String>)> {
    let cg_path = std::path::PathBuf::from(format!("/proc/{pid}/cgroup"));
    let cg = crate::core::fallback::gone(std::fs::read_to_string(&cg_path), "process detail", &cg_path)?;
    let cmd_path = std::path::PathBuf::from(format!("/proc/{pid}/cmdline"));
    let cmd = crate::core::fallback::gone(std::fs::read(&cmd_path), "process detail", &cmd_path).map(|b| String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string())?;
    // fallback: an unreadable /proc link shows empty
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.display().to_string()).unwrap_or_default();
    let mut project = ctx.cfg.project_roots.iter().find_map(|r| {
        // fallback: a working directory outside every project root belongs to no project
        std::path::Path::new(&cwd).strip_prefix(r).ok().and_then(|p| p.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned())
    });
    if project.is_none() {
        static R: OnceLock<Regex> = OnceLock::new();
        project = re(&R, r"/Code/([^/\s]+)/").captures(&cmd).map(|m| m[1].to_string());
    }
    Some((cg.contains(jobs_cg), cmd, project))
}

/// The status as the `json` command prints it. Keys of features built in later stages (agents, headline, disks) are absent.
pub fn to_json(s: &Status) -> Value {
    let g = &s.machine.gpu;
    let gpu = g.as_ref().map(|g| {
        json!({"name": g.name, "util": g.util, "mem_used": g.mem_used, "mem_total": g.mem_total, "temp": g.temp, "fan": g.fan,
               "power": g.power, "power_limit": g.power_limit, "throttle": g.throttle})
    });
    let m = &s.machine;
    let mut v = json!({
        "t": s.t,
        "machine": {"ncpu": m.ncpu, "load": m.load, "cpu_busy": m.cpu_busy, "mem_total": m.mem_total, "mem_avail": m.mem_avail,
                    "swap_used": m.swap_used, "swap_free": m.swap_free, "swap_total": m.swap_total, "gpu": gpu},
        "jobs": s.jobs.iter().map(record_value).collect::<Vec<_>>(),
        "gpu_queue": s.gpu_queue,
        "projects": s.projects.iter().map(|p| json!({"project": p.project, "jobs": p.jobs, "queued": p.queued, "paused": p.paused,
            "cpu_now": p.cpu_now, "mem": p.mem, "unmanaged_cpu": p.unmanaged_cpu})).collect::<Vec<_>>(),
        "unmanaged": s.unmanaged.iter().map(|u| json!({"pid": u.pid, "cpu_now": u.cpu_now, "rss": u.rss, "project": u.project, "cmd": u.cmd})).collect::<Vec<_>>(),
        "bad_records": s.bad_records,
    });
    // only when a chain reaches a run no longer listed
    if !s.refs.is_empty() {
        v["refs"] = json!(s.refs.iter().map(record_value).collect::<Vec<_>>());
    }
    // present only while `nvidia-smi` fails
    if let Some(s) = m.gpu_stale_s {
        v["machine"]["gpu_stale_s"] = json!(s);
    }
    if let Some(e) = &m.gpu_error {
        v["machine"]["gpu_error"] = json!(e);
    }
    // each unreadable record file by name and cause (only when there is one: Python's status has no such key)
    if !s.bad_files.is_empty() {
        v["bad_files"] = json!(s.bad_files.iter().map(|(f, e)| json!({"file": f, "error": e})).collect::<Vec<_>>());
    }
    v
}

/// A record as a JSON object (key order kept).
pub fn record_value(j: &JobRecord) -> Value {
    let mut m = Map::new();
    for k in j.keys() {
        // fallback: an unmeasured value is shown as null, as Python None
        m.insert(k.clone(), j.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values: a 600 ms window, the work started `lead` before its end and never a longer wait than the window.
    #[test]
    fn work_inside_the_window_adds_nothing_to_it() {
        let ms = Duration::from_millis;
        // (lead, how long the work takes) -> (when the work starts, when the call returns)
        for (lead, takes, starts, ends) in [(200, 150, 400, 600), (200, 900, 400, 1300), (700, 100, 0, 600), (0, 0, 600, 600)] {
            let clock = std::cell::Cell::new(Duration::ZERO);
            let started = in_window(
                || clock.get(),
                |d| clock.set(clock.get() + d),
                ms(lead),
                || {
                    let at = clock.get();
                    clock.set(at + ms(takes));
                    at
                },
            );
            assert_eq!((started, clock.get()), (ms(starts), ms(ends)), "lead {lead}, work {takes}");
        }
    }

    /// A context over a fresh scratch state folder.
    fn scratch_ctx(name: &str) -> Ctx {
        let d = crate::core::testutil::scratch(name);
        let home = d.display().to_string();
        let cfg = crate::core::config::Config::parse(Some(&format!("state_dir = \"{home}/state\"\n")), "test", &|k| (k == "HOME").then(|| home.clone())).unwrap();
        let ctx = Ctx::with_config(cfg, d);
        ctx.state.ensure_dirs().unwrap();
        ctx
    }

    /// Write a record the way the job manager does (temp file, rename). `unit_prefix` is another build's, so no status marks it lost.
    fn put(ctx: &Ctx, id: &str, fields: Value) {
        let mut v = json!({"id": id, "unit_prefix": "other-"});
        v.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        let g = ctx.state.lock_db().unwrap();
        ctx.state.write_job(&g, &mut JobRecord::from_value(v).unwrap()).unwrap();
    }

    /// The status through `cache` with the clock stopped at `now`, so no record ages while a test runs.
    fn status_at(ctx: &Ctx, cache: &mut JobCache, now: f64) -> Status {
        sampled(ctx, cache, None, false, &|| now).unwrap()
    }

    /// The job lists of a status.
    fn lists(s: &Status) -> Value {
        let v = to_json(s);
        json!([v["jobs"], v["refs"], v["gpu_queue"], s.bad_records])
    }

    /// The status through the long-lived cache, after checking it against one that reads every file.
    fn same_as_fresh(ctx: &Ctx, cache: &mut JobCache, now: f64, step: &str) -> Value {
        let kept = lists(&status_at(ctx, cache, now));
        assert_eq!(kept, lists(&status_at(ctx, &mut JobCache::new(), now)), "{step}");
        kept
    }

    /// The row of `id`; `refs` is left out of a status that has none.
    fn row<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
        match list {
            Value::Null => None,
            _ => list.as_array().expect("a list").iter().find(|j| j["id"] == id),
        }
    }

    // Expected values: read off the records written here (elapsed = ended - started) and the listing rule (live, held, ended < 24 h).
    #[test]
    fn a_kept_cache_shows_what_a_full_read_shows() {
        let ctx = scratch_ctx("status_cache");
        let mut c = JobCache::new();
        let now = when::now();
        let (old, held, run) = ("0101-000000-0001", "0101-000000-0002", "0101-000000-0003");
        put(&ctx, old, json!({"state": "failed", "why": "the fit", "cmd": "python fit.py", "submitted": 1000.0, "started": 1000.0, "ended": 1040.0, "exit": 1}));
        put(&ctx, held, json!({"state": "held", "submitted": 2000.0, "after": [old]}));
        let v = same_as_fresh(&ctx, &mut c, now, "first");
        assert!(row(&v[0], old).is_none(), "ended long ago: not listed");
        let r = row(&v[1], old).expect("named by the held job's chain");
        assert_eq!((&r["name"], &r["elapsed"], &r["fail_kind"], &r["has_ended"]), (&json!("fit.py"), &json!(40), &json!("broke"), &json!(true)));

        put(&ctx, run, json!({"state": "running", "submitted": now, "started": now}));
        assert!(row(&same_as_fresh(&ctx, &mut c, now, "a job added")[0], run).is_some());
        put(&ctx, run, json!({"state": "running", "why": "changed", "submitted": now, "started": now}));
        assert_eq!(row(&same_as_fresh(&ctx, &mut c, now, "a live record changed")[0], run).unwrap()["why"], "changed");
        put(&ctx, run, json!({"state": "done", "submitted": now, "started": now, "ended": now, "exit": 0}));
        assert_eq!(row(&same_as_fresh(&ctx, &mut c, now, "a job ended")[0], run).unwrap()["state"], "done");
        put(&ctx, old, json!({"state": "failed", "why": "reviewed", "submitted": 1000.0, "started": 1000.0, "ended": 1040.0, "exit": 1}));
        assert_eq!(row(&same_as_fresh(&ctx, &mut c, now, "an ended record rewritten")[1], old).unwrap()["why"], "reviewed");
        crate::core::state::remove_file(&ctx.state.job_path(old)).unwrap();
        assert!(row(&same_as_fresh(&ctx, &mut c, now, "a record deleted")[1], old).is_none());

        std::fs::write(ctx.state.job_path("0101-000000-0009"), "not a record").unwrap();
        assert_eq!(same_as_fresh(&ctx, &mut c, now, "a new unreadable record")[3], 1);
        std::fs::write(ctx.state.job_path(run), "torn").unwrap();
        let kept = lists(&status_at(&ctx, &mut c, now));
        assert_eq!(row(&kept[0], run).unwrap()["state"], "done", "its last good copy");
    }

    // A record that ended long ago gets its fields only when something names it: every way of coming to be named, or to stop
    // being long ended, between two statuses of one kept cache. Expected values: read off the records written here.
    #[test]
    fn a_long_ended_record_named_later_shows_what_it_showed_before() {
        let ctx = scratch_ctx("status_named_later");
        let mut c = JobCache::new();
        let now = when::now();
        let id = |n: u32| format!("0101-000000-{n:04}");
        let (older, skipped, other, held) = (id(1), id(2), id(3), id(4));
        put(&ctx, &older, json!({"state": "stopped", "why": "older", "submitted": 1000.0, "started": 1000.0, "ended": 1010.0, "env_file": "/x"}));
        put(&ctx, &skipped, json!({"state": "skipped", "why": "skipped", "submitted": 2000.0, "ended": 2005.0, "after": [older]}));
        put(&ctx, &other, json!({"state": "done", "why": "other", "submitted": 3000.0, "started": 3000.0, "ended": 3007.0, "paused_sec": 2.0, "on": "m1", "exit": 0}));
        let v = same_as_fresh(&ctx, &mut c, now, "warm, nothing named");
        assert_eq!((&v[0], &v[1]), (&json!([]), &Value::Null));

        put(&ctx, &held, json!({"state": "held", "submitted": 4000.0, "after": [skipped]}));
        let v = same_as_fresh(&ctx, &mut c, now, "a new held job names a cached old record");
        assert_eq!(v[1].as_array().unwrap().len(), 2, "the chain goes on through the old record");
        let r = row(&v[1], &older).unwrap();
        assert_eq!((&r["elapsed"], &r["has_ended"], &r["node"], r.get("env_file")), (&json!(10), &json!(true), &Value::Null, None));
        assert!(row(&v[0], &held).unwrap()["dead_dep"].as_str().unwrap().contains("was skipped: skipped"));

        put(&ctx, &held, json!({"state": "held", "submitted": 4000.0, "after": [other]}));
        let v = same_as_fresh(&ctx, &mut c, now, "repointed");
        assert!(row(&v[1], &older).is_none());
        let r = row(&v[1], &other).unwrap();
        assert_eq!((&r["elapsed"], &r["node"], &r["fail_kind"]), (&json!(5), &json!("m1"), &Value::Null));

        put(&ctx, &other, json!({"state": "running", "why": "again", "submitted": 3000.0, "started": now}));
        let v = same_as_fresh(&ctx, &mut c, now, "a long-ended record rewritten to live");
        assert_eq!(row(&v[0], &other).unwrap()["state"], "running");
        assert!(row(&v[1], &other).is_none());

        // it ends 1 s short of 24 h ago and crosses the line between two statuses 2 s apart
        put(&ctx, &other, json!({"state": "done", "why": "edge", "submitted": 3000.0, "started": 3000.0, "ended": now - RECENT_S + 1.0, "exit": 0}));
        let v = same_as_fresh(&ctx, &mut c, now, "ended just short of 24 h ago");
        assert!(row(&v[0], &other).is_some());
        let later = now + 2.0;
        // the line is crossed inside one status, after its two listings: the record is shown once, as a status made later shows it
        let calls = std::cell::Cell::new(0);
        let clock = || {
            calls.set(calls.get() + 1);
            if calls.get() <= 2 { now } else { later }
        };
        let crossing = lists(&sampled(&ctx, &mut c, None, false, &clock).unwrap());
        assert_eq!(calls.get(), 3, "one reading per listing and one for the status");
        let v = same_as_fresh(&ctx, &mut c, later, "now over 24 h ago, file unchanged");
        assert_eq!(crossing, v);
        assert!(row(&v[0], &other).is_none());
        assert_eq!(row(&v[1], &other).unwrap()["why"], "edge");
    }

    #[test]
    fn a_second_sample_parses_no_unchanged_record() {
        let ctx = scratch_ctx("status_parses");
        let mut c = JobCache::new();
        c.settle_at_once();
        for n in 0..20 {
            put(&ctx, &format!("0101-000000-{n:04x}"), json!({"state": "done", "submitted": 1000.0, "ended": 1001.0, "exit": 0}));
        }
        status_with(&ctx, &mut c, None).unwrap();
        assert_eq!(c.parses(), 20, "each file once, though a status lists twice");
        status_with(&ctx, &mut c, None).unwrap();
        assert_eq!(c.parses(), 20);
    }

    #[test]
    fn damaged_progress_file_is_empty_and_logged_once() {
        // Review finding: `[[1.0, 0.1` made the whole `job ls` fail; Python reads it as no steps.
        let d = crate::core::testutil::scratch("progress_damaged");
        let p = d.join("1217-120500-ab01.json");
        std::fs::write(&p, "[[1.0, 0.1").unwrap();
        assert!(read_steps(&p).unwrap().is_empty());
        let key = format!("damaged progress file\0{}", p.display());
        assert!(!crate::core::fallback::used_once(&p.display().to_string(), "damaged progress file", "x", "x"), "first read logs; a second does not: {key}");
        std::fs::write(&p, "[[1.5, 0.25, null]]").unwrap();
        assert_eq!(read_steps(&p).unwrap(), vec![(1.5, 0.25, None)]);
        assert!(read_steps(&d.join("missing.json")).unwrap().is_empty());
    }

    #[test]
    fn g_format_as_python() {
        // Values from Python's format(x, "g").
        for (x, want) in [(6.0, "6"), (13.0, "13"), (0.5, "0.5"), (1e6, "1e+06"), (123456.0, "123456"), (1234567.0, "1.23457e+06"), (0.0001, "0.0001"), (0.00001, "1e-05"), (2.5, "2.5")] {
            assert_eq!(fmt_g(x), want, "{x}");
        }
    }

    #[test]
    fn progress_forms() {
        let d = crate::core::testutil::scratch("progress");
        let p = d.join("a.log");
        std::fs::write(&p, "x\nPROGRESS 6/13 fitting\n").unwrap();
        let pr = log_progress(p.to_str().unwrap()).unwrap();
        assert_eq!((pr.done, pr.total, pr.label.as_str()), (Some(6.0), Some(13.0), "fitting"));
        assert!((pr.frac - 6.0 / 13.0).abs() < 1e-12);
        std::fs::write(&p, "PROGRESS 46% half\r\n").unwrap();
        let pr = log_progress(p.to_str().unwrap()).unwrap();
        assert_eq!((pr.done, pr.frac), (None, 0.46));
        std::fs::write(&p, " 40%|####      | 4/10 [00:01<00:02]\r").unwrap();
        let pr = log_progress(p.to_str().unwrap()).unwrap();
        assert_eq!((pr.done, pr.total), (Some(4.0), Some(10.0)));
        std::fs::write(&p, "nothing here\n").unwrap();
        assert!(log_progress(p.to_str().unwrap()).is_none());
        assert!(log_progress(d.join("missing").to_str().unwrap()).is_none());
    }

    #[test]
    fn time_left_rules() {
        let pr = |frac, done| Progress { done, total: None, frac, label: String::new(), at: 0.0 };
        // a percentage only: a straight line after 60 s
        assert_eq!(time_left(100.0, &pr(0.25, None), &[]), Some(300.0));
        assert_eq!(time_left(50.0, &pr(0.25, None), &[]), None);
        assert_eq!(time_left(100.0, &pr(0.25, Some(1.0)), &[]), None);
        // steps: 3 steps ten seconds apart, 0.1 each, now at 0.3: 10 s per 0.1, 0.7 left -> 70 s
        let steps = [(0.0, 0.1, None), (10.0, 0.2, None), (20.0, 0.3, None)];
        assert_eq!(time_left(20.0, &pr(0.3, None), &steps), Some(70.0));
    }

    // Expected values: the 30 s reuse and 10 s retry of the spec, applied to the times typed in here.
    #[test]
    fn a_failing_gpu_reading_is_reused_30_s_and_retried_every_10_s() {
        let good = || parse_gpu("X, 12, 1, 2, 41, 30, 20.5, 250.0, 0x0\n");
        let fail = || -> Res<Option<Gpu>> { Err(Error::Other("nvidia-smi timed out".into()).into()) };
        let calls = std::cell::Cell::new(0);
        let failing = || {
            calls.set(calls.get() + 1);
            fail()
        };
        let mut c = GpuCache::default();
        let r = c.read_with(100.0, || good().map(Some));
        assert_eq!((r.gpu.map(|g| g.util), r.stale_s, r.error), (Some(12), None, None));
        let before = crate::core::fallback::count();
        for (now, stale, tried) in [(105.0, 5.0, 1), (114.0, 14.0, 1), (116.0, 16.0, 2), (130.0, 30.0, 3)] {
            let r = c.read_with(now, failing);
            assert_eq!((r.gpu.map(|g| g.util), r.stale_s, r.error, calls.get()), (Some(12), Some(stale), None, tried), "at {now}");
        }
        assert!(crate::core::fallback::count() >= before + 3);
        let r = c.read_with(131.0, failing);
        assert!(r.gpu.is_none() && r.stale_s.is_none() && r.error.as_deref().is_some_and(|e| e.contains("timed out")), "{r:?}");
        assert_eq!(calls.get(), 3, "131 is within 10 s of the try at 130");
        let r = c.read_with(141.0, || good().map(Some));
        assert_eq!((r.gpu.map(|g| g.util), r.stale_s, r.error), (Some(12), None, None));
        // no nvidia-smi is no GPU, not an error
        let r = GpuCache::default().read_with(0.0, || Ok(None));
        assert!(r.gpu.is_none() && r.error.is_none(), "{r:?}");
    }

    #[test]
    fn gpu_line() {
        let g = parse_gpu("NVIDIA GeForce RTX 2080 Ti, 12, 1024, 11264, 41, 30, 20.5, 250.0, 0x0000000000000004\n").unwrap();
        assert_eq!((g.util, g.mem_used, g.mem_total, g.temp), (12, 1024 << 20, 11264 << 20, Some(41.0)));
        assert_eq!(g.throttle, ["power cap"]);
        let g = parse_gpu("X, 0, 1, 2, [N/A], [N/A], [N/A], [N/A], 0x0\n").unwrap();
        assert_eq!(g.temp, None);
        assert!(parse_gpu("X, 0, 1\n").is_err());
        assert!(parse_gpu("").is_err());
    }

    #[test]
    fn stall_note_needs_a_quiet_log() {
        let d = crate::core::testutil::scratch("stall");
        let log = d.join("l.log");
        std::fs::write(&log, "x").unwrap();
        let mt = std::fs::metadata(&log).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let j = |st: f64, state: &str| JobRecord::parse(&format!(r#"{{"id":"a","state":"{state}","stalled":{st},"log":"{}"}}"#, log.display())).unwrap();
        assert_eq!(stall_note(&j(mt + 5.0, "running"), mt + 125.0).unwrap(), "May be stuck: no output for 2 min");
        assert_eq!(stall_note(&j(mt - 5.0, "running"), mt + 125.0), None); // output after the mark hides it
        assert_eq!(stall_note(&j(mt + 5.0, "paused"), mt + 125.0), None);
    }
}
