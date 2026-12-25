//! `job run --on MACHINE`: run the command on a cluster machine (Part A of plan/specs/machines_map_build.md; reference: the Python draft
//! `job.py` at commit 38ab811 in `~/opt/jobs-run-on`).
//!
//! The job stays a local job whose command is one ssh call, so records, logs, `--after` chains and the dashboard work as for any job.
//! What differs: no PC memory check and no PC GPU queue (a per-machine queue instead), and the code is a pushed commit unpacked on the
//! machine.
//!
//! Environments (25 Dec 2026: a tree with another `pixi.lock` reinstalled the shared one under a running job, which died): the code folder
//! `<root>/h_<commit>-<env>` links its `.pixi` to `<root>/env_<env>/.pixi`, `<env>` a hash of `pixi.lock` (and of the machine's other
//! `env_files` but `pixi.toml`). That environment is installed once, by the first run that needs it, and never again; runs use
//! `pixi run --no-install`, so no start rewrites what another job runs from. Every network call goes through [`ssh_run`] (and the `rsync` of [`fetch_results`]); the program name is a parameter, so tests
//! put a stand-in `ssh` in place and never reach a real machine.

use super::backend::Backend;
use super::control::reconcile;
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, State};
use crate::core::{when, Error, Result};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The ssh options of `tools/cluster_status.py`: one shared connection per node (ControlMaster), no prompts.
pub const SSH_OPTS: [&str; 10] =
    ["-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "ControlMaster=auto", "-o", "ControlPath=~/.ssh/cm-cluster-%C", "-o", "ControlPersist=60"];
/// The ssh options of a job's own connections (its long run or follow, its fetch): no shared connection. A shared master started by one
/// job lives in that job's process group and dies when the job ends, taking every other job's session through it down (exit 255):
/// three followers of 21 Dec 2026 ended together the second the first one finished.
pub const SSH_OWN_OPTS: [&str; 8] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "ControlMaster=no", "-o", "ControlPath=none"];
/// What an `--on` job holds on this PC (its ssh client): about 0.1 GB.
pub const ON_MEM: u64 = 100 << 20;
/// The files that make up the environment. A change to `pixi.lock` gets an environment of its own; `pixi.toml` changes nothing that
/// `pixi.lock` does not; any other file must not differ between the newest `h_*` folder's commit and the commit to run (what it builds
/// is made by hand).
pub const ENV_FILES: [&str; 2] = ["pixi.toml", "pixi.lock"];
/// Thread variables set on the machine from `--threads`.
pub const THREAD_VARS: [&str; 7] = ["OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS", "RAYON_NUM_THREADS", "NUMBA_NUM_THREADS", "POLARS_MAX_THREADS", "JOB_THREADS"];
/// The time one ssh call may take (the code copy).
const SSH_TIMEOUT: Duration = Duration::from_secs(600);

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Other(msg.into()))
}

/// One machine of the config file.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    pub name: String,
    /// The ssh alias.
    pub ssh: String,
    /// The working root on the machine (shared-disk layout: `<root>/<project>`, `<root>/h_<commit>-<env>`, `<root>/env_<env>`).
    pub root: String,
    /// The machine's pixi binary.
    pub pixi: String,
    /// Paths that must match between the base folder's commit and the new one, else the run is refused.
    pub env_files: Vec<String>,
    /// Variables exported before the command (the `env` table), in name order; a value may name a remote variable as `$NAME`.
    pub env: Vec<(String, String)>,
    /// What a job on this machine may take; all absent: no limit.
    pub limits: Limits,
}

/// An amount of GPU memory in MiB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mib(pub u64);

/// A machine's optional keys for a shared machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    /// Only `--gpu` jobs run here.
    pub gpu_only: bool,
    /// The most threads a job gets.
    pub max_threads: Option<u32>,
    /// A `--gpu` job picks a free GPU before it starts; the free memory it needs unless `--gpu-mem` says.
    pub gpu_pick: Option<Mib>,
    /// Temporary files and caches go to the machine's own /tmp, not the shared disk.
    pub local_scratch: bool,
    /// A run is refused when the root's disk has less free (GB of 1024^3 bytes).
    pub min_free_gb: Option<f64>,
}

/// What one job asks of its machine, for [`remote_command`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Asks<'a> {
    /// The environment folder of [`prepare_code`], installed by the run when it is not yet. None: none to install.
    pub env: Option<&'a str>,
    /// Pick a GPU with at least this much free memory.
    pub pick: Option<Mib>,
    /// The job's `--disk`, in bytes.
    pub disk: Option<u64>,
}

/// The free GPU memory a picked GPU needs when neither `gpu_mem_gb` nor `--gpu-mem` says.
const GPU_MEM_GB: f64 = 8.0;
/// The variables `local_scratch` points at the run's scratch folder.
const SCRATCH_VARS: [&str; 3] = ["TMPDIR", "XDG_CACHE_HOME", "PIXI_CACHE_DIR"];

/// A positive, finite number of GB.
fn gb_value(x: f64) -> Option<f64> {
    (x.is_finite() && x > 0.0).then_some(x)
}

fn mib(gb: f64) -> Mib {
    Mib((gb * 1024.0).ceil() as u64)
}

/// The limit keys of one machine's table; a wrong type is refused naming the key.
fn read_limits(t: &toml::Table, file: &Path, name: &str) -> Result<Limits> {
    let wrong = |key: &str, want: &str| Error::Other(format!("job run --on: {}: machine {name:?}: `{key}` must be {want}", file.display()));
    let flag = |key: &str| match t.get(key) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| wrong(key, "true or false")),
    };
    let gb = |key: &str| {
        let Some(v) = t.get(key) else { return Ok(None) };
        let x = v.as_float().or_else(|| v.as_integer().map(|i| i as f64)); // fallback: TOML writes a whole number as an integer
        x.and_then(gb_value).map(Some).ok_or_else(|| wrong(key, "a number of GB above 0"))
    };
    let max_threads = match t.get("max_threads") {
        None => None,
        Some(v) => match v.as_integer().map(u32::try_from) {
            Some(Ok(n)) if n > 0 => Some(n),
            _ => return Err(wrong("max_threads", "a whole number, 1 or more")),
        },
    };
    let (pick, gpu_mem) = (flag("gpu_pick")?, gb("gpu_mem_gb")?);
    if !pick && gpu_mem.is_some() {
        return Err(wrong("gpu_mem_gb", "set only together with gpu_pick = true"));
    }
    Ok(Limits {
        gpu_only: flag("gpu_only")?,
        max_threads,
        // fallback: `gpu_mem_gb` is optional; 8 GB is its documented default
        gpu_pick: pick.then(|| mib(gpu_mem.unwrap_or(GPU_MEM_GB))),
        local_scratch: flag("local_scratch")?,
        min_free_gb: gb("min_free_gb")?,
    })
}

/// Refuse a job the machine's limits do not allow, before anything is sent there. Returns the free GPU memory the job's GPU pick
/// needs (None: no pick).
pub fn check_asks(m: &Machine, gpu: bool, gpu_mem: Option<&str>, threads: Option<i64>) -> Result<Option<Mib>> {
    let name = &m.name;
    if m.limits.gpu_only && !gpu {
        return err(format!("job run: machine {name} takes only GPU jobs (gpu_only): add --gpu"));
    }
    if gpu && !m.limits.gpu_only && m.limits.gpu_pick.is_none() {
        return err("job run: --gpu is the PC's GPU queue; with --on the job uses the machine's own GPUs (add --share to run beside other jobs there)");
    }
    if let (Some(t), Some(max)) = (threads, m.limits.max_threads) {
        if t > i64::from(max) {
            return err(format!("job run: --threads {t} is over machine {name}'s max_threads = {max}"));
        }
    }
    let Some(asked) = gpu_mem else { return Ok(m.limits.gpu_pick.filter(|_| gpu)) };
    if !gpu || m.limits.gpu_pick.is_none() {
        return err(format!("job run: --gpu-mem only goes with --gpu on a machine with gpu_pick = true (machine {name})"));
    }
    match asked.trim_end_matches(['G', 'g']).parse::<f64>().map(gb_value) {
        Ok(Some(x)) => Ok(Some(mib(x))),
        _ => err(format!("job run: --gpu-mem is a number of GB above 0, like 12, not {asked:?}")),
    }
}

/// The thread count of a job: `--threads` when given (checked by [`check_asks`]), else the machine's `probed` threads capped at
/// `max_threads`, else half of them.
pub fn threads_for(m: &Machine, probed: u32, asked: Option<u32>) -> u32 {
    match (asked, m.limits.max_threads) {
        (Some(t), _) => t,
        (None, Some(max)) => probed.min(max),
        (None, None) => (probed / 2).max(1),
    }
}

/// The POSIX sh function `job_gpu_pick NEED_MIB`: export CUDA_VISIBLE_DEVICES for the lowest-index GPU with no process of another
/// user and NEED_MIB free; with none, print why each GPU is taken and return 3. A process whose owner cannot be read counts as
/// another user's. PCI_BUS_ID makes CUDA number the GPUs as nvidia-smi does.
const GPU_PICK: &str = r#"job_gpu_pick() {
    need=$1
    me=$(id -u) || return 3
    gpus=$(nvidia-smi --query-gpu=index,uuid,memory.free --format=csv,noheader,nounits) || { echo "job run --on: gpu_pick: refused: nvidia-smi could not list the GPUs"; return 3; }
    apps=$(nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader) || { echo "job run --on: gpu_pick: refused: nvidia-smi could not list the GPU processes"; return 3; }
    why=
    while IFS=', ' read -r i uuid free; do
        others=
        while IFS=', ' read -r on pid; do
            [ -n "$on" ] && [ "$on" = "$uuid" ] || continue
            owner=$(ps -o uid= -p "$pid" | tr -d ' ')
            [ "$owner" = "$me" ] && continue
            name=$(ps -o user= -p "$pid" | tr -d ' ')
            others="$others pid $pid (${name:-owner unknown})"
        done <<APPS
$apps
APPS
        if [ -n "$others" ]; then why="$why; GPU $i: other user's$others"; continue; fi
        case $free in
            ''|*[!0-9]*) why="$why; GPU $i: free memory unknown ($free)" ;;
            *)
                if [ "$free" -ge "$need" ]; then
                    export CUDA_DEVICE_ORDER=PCI_BUS_ID CUDA_VISIBLE_DEVICES="$i"
                    echo "GPU picked: $i (free $free MiB)"
                    return 0
                fi
                why="$why; GPU $i: only $free MiB free" ;;
        esac
    done <<GPUS
$(printf '%s\n' "$gpus" | sort -t, -k1 -n)
GPUS
    echo "job run --on: gpu_pick: refused: no free GPU (need $need MiB free and no other user's process)$why"
    return 3
}"#;

/// The sh function `job_env`: install the environment folder once. `.ready` marks a whole one; `.installing` (a folder: making it is
/// atomic, on a shared disk too) lets one run install while the others wait, at most 30 minutes; a failed or stopped install removes it.
const ENV_READY: &str = r####"job_env() {
    E=__ENV__
    echo "### environment: $E"
    [ -d "$E" ] || { echo "job run --on: environment: refused: no folder $E"; return 3; }
    n=0
    while [ ! -f "$E/.ready" ]; do
        if mkdir "$E/.installing" 2>/dev/null; then
            (
                trap 'rmdir "$E/.installing"' EXIT; trap 'exit 143' TERM INT
                [ -f "$E/.ready" ] && exit 0
                echo "### installing the environment from pixi.lock"
                __PIXI__ install --frozen --manifest-path "$E/pixi.toml" || exit
                # pixi records the path it installed to and refuses the same environment through a link, as every code folder uses it
                for r in "$E"/.pixi/envs/*/conda-meta/pixi_env_prefix; do [ ! -f "$r" ] || mv "$r" "$r.moved" || exit; done
                : > "$E/.ready"
            ) || { echo "job run --on: environment: refused: pixi install failed in $E"; return 3; }
        else
            [ "$n" -lt 360 ] || { echo "job run --on: environment: refused: $E/.installing is 30 min old; if no run is installing it, remove that folder"; return 3; }
            [ "$n" -gt 0 ] || echo "### waiting: another run is installing this environment"
            n=$((n+1)); sleep 5
        fi
    done
}
"####;

/// What the detached runner does for the machine's limits before the command: `(setup lines, checks that must pass)`.
fn limit_lines(m: &Machine, asks: &Asks, overridden: &[(String, &str)]) -> (String, Vec<String>) {
    let (mut setup, mut checks) = (String::new(), Vec::new());
    if m.limits.local_scratch {
        // made new (a folder someone else put there is refused) and removed however the run ends, a stop included
        setup += &format!(
            "S=\"/tmp/$(id -un)-job-${{1##*/}}\"\nif ! mkdir -m 700 \"$S\"; then echo \"job run --on: local_scratch: refused: cannot make $S\"; echo 3 > \"$1/exit\"; exit 3; fi\ntrap 'rm -rf \"$S\"' EXIT; trap 'exit 143' TERM INT\nexport {}\n",
            SCRATCH_VARS.map(|v| format!("{v}=\"$S\"")).join(" ")
        );
    }
    for (key, limit) in overridden {
        setup += &format!("echo \"### {limit}: overrides the machine's env entry {key}\"\n");
    }
    if let Some(min) = m.limits.min_free_gb {
        let kib = |gb: f64| (gb * 1048576.0).ceil() as u64;
        let disk_gb = asks.disk.map(|b| b as f64 / 1073741824.0).filter(|d| *d > min);
        let (need, limit) = match disk_gb {
            Some(d) => (kib(d), format!("this job's --disk {d:.1} GB")),
            None => (kib(min), format!("min_free_gb = {min} GB")),
        };
        setup += &format!(
            "job_disk_check() {{\n    R={}\n    free=$(df -Pk \"$R\" | awk 'NR==2{{print $4}}')\n    case $free in ''|*[!0-9]*) echo \"job run --on: {name}: refused: cannot read the free space of $R (df -Pk)\"; return 3 ;; esac\n    [ \"$free\" -ge {need} ] || {{ echo \"job run --on: {name}: refused: $(awk -v k=\"$free\" 'BEGIN{{printf \"%.1f\", k/1048576}}') GB free on $R, under {limit}\"; return 3; }}\n}}\n",
            remote_path(&m.root),
            name = literal(&m.name),
        );
        checks.push("job_disk_check".to_string());
    }
    if let Some(env) = asks.env {
        setup += &ENV_READY.replace("__ENV__", &remote_path(env)).replace("__PIXI__", &remote_path(&m.pixi));
        checks.push("job_env".to_string());
    }
    if let Some(Mib(need)) = asks.pick {
        setup += GPU_PICK;
        setup.push('\n');
        checks.push(format!("job_gpu_pick {need}"));
    }
    (setup, checks)
}

/// The machines of `file` (sorted by name); a machine named in `never_on` (the config key: hosts that banned this PC) is refused. A missing or unreadable file, or an entry without `ssh` and `root`, is an error.
pub fn load_machines(file: &Path, never_on: &[String]) -> Result<Vec<Machine>> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) => {
            return err(format!(
                "job run --on: no machine list: {e}. Write {} with one table per machine: [node1] ssh = \"node1\", root = \"~/work\".",
                file.display()
            ))
        }
    };
    let raw: toml::Table = text.parse().map_err(|e| Error::Other(format!("job run --on: {} is not valid TOML: {e}", file.display())))?;
    let mut out = Vec::new();
    for (name, v) in &raw {
        let t = v.as_table();
        let field = |k: &str| t.and_then(|t| t.get(k)).and_then(toml::Value::as_str).filter(|s| !s.is_empty());
        let (Some(ssh), Some(root)) = (field("ssh"), field("root")) else {
            return err(format!("job run --on: {}: machine {name:?} needs `ssh` (the alias) and `root` (its working root)", file.display()));
        };
        if never(never_on, name) || never(never_on, ssh) {
            return err(format!("job run --on: {name:?} is never allowed (it banned this PC); remove it from {}", file.display()));
        }
        let env_files = match t.and_then(|t| t.get("env_files")) {
            None => ENV_FILES.iter().map(|s| s.to_string()).collect(),
            Some(toml::Value::Array(a)) => {
                let v: Option<Vec<String>> = a.iter().map(|x| x.as_str().map(String::from)).collect();
                match v {
                    Some(v) => v,
                    None => return err(format!("job run --on: {}: machine {name:?}: `env_files` must be a list of paths", file.display())),
                }
            }
            Some(_) => return err(format!("job run --on: {}: machine {name:?}: `env_files` must be a list of paths", file.display())),
        };
        let mut env: Vec<(String, String)> = Vec::new();
        match t.and_then(|t| t.get("env")) {
            None => {}
            Some(toml::Value::Table(e)) => {
                for (k, v) in e {
                    let good = k.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c == '_') && k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                    match v.as_str() {
                        Some(v) if good => env.push((k.clone(), v.to_string())),
                        _ => return err(format!("job run --on: {}: machine {name:?}: `env` must map NAMES (A-Z, 0-9, _) to strings; {k:?} does not", file.display())),
                    }
                }
            }
            Some(_) => return err(format!("job run --on: {}: machine {name:?}: `env` must be a table of NAME = \"value\"", file.display())),
        }
        env.sort();
        // fallback: `pixi` is optional in the machine list; the documented default is the pixi of a standard install
        let pixi = field("pixi").unwrap_or("~/.pixi/bin/pixi");
        let limits = match t {
            Some(t) => read_limits(t, file, name)?,
            None => unreachable!("an entry that is not a table has no `ssh` and was refused above"),
        };
        out.push(Machine { name: name.clone(), ssh: ssh.to_string(), root: root.to_string(), pixi: pixi.to_string(), env_files, env, limits });
    }
    Ok(out)
}

/// Whether `name` is one of `never_on`, ignoring case.
fn never(never_on: &[String], name: &str) -> bool {
    never_on.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// The machine called `name`; unknown and never-allowed names are refused (the unknown one with the list of known names).
pub fn machine_for(file: &Path, never_on: &[String], name: &str) -> Result<Machine> {
    let ms = load_machines(file, never_on)?;
    if never(never_on, name) {
        return err(format!("job run --on: {name:?} is never allowed (it banned this PC)"));
    }
    match ms.iter().find(|m| m.name == name) {
        Some(m) => Ok(m.clone()),
        None => {
            let known: Vec<&str> = ms.iter().map(|m| m.name.as_str()).collect();
            err(format!("job run --on: unknown machine {name:?}; known: {}", if known.is_empty() { "none".into() } else { known.join(", ") }))
        }
    }
}

/// One command word for the machine's shell: quoted as `sq`, except `$JOB_CODE`, `${JOB_CODE}`, `$HOME` and `${HOME}`, which expand on
/// the machine (every real `--on` command names its code folder; the user's first runs failed on a literal `$JOB_CODE`).
pub fn word_q(s: &str) -> String {
    const VARS: [&str; 2] = ["JOB_CODE", "HOME"];
    let (mut out, mut lit, mut rest) = (String::new(), String::new(), s);
    while !rest.is_empty() {
        let hit = VARS.iter().find_map(|v| {
            let braced = format!("${{{v}}}");
            if rest.starts_with(&braced) {
                return Some((v, braced.len()));
            }
            let bare = format!("${v}");
            let next = rest[bare.len().min(rest.len())..].chars().next();
            (rest.starts_with(&bare) && !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')).then_some((v, bare.len()))
        });
        match hit {
            Some((v, n)) => {
                if !lit.is_empty() {
                    out += &sq(&lit);
                    lit.clear();
                }
                out += &format!("\"${v}\"");
                rest = &rest[n..];
            }
            None => {
                let c = rest.chars().next().expect("rest is not empty");
                lit.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    if !lit.is_empty() || out.is_empty() {
        out += &sq(&lit);
    }
    out
}

/// Python's `shlex.quote`.
pub fn sq(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// A path for the machine's shell, double-quoted so a leading `~` becomes `$HOME` there and nothing else but `$` expands.
pub fn remote_path(p: &str) -> String {
    let (head, rest) = if p == "~" {
        ("$HOME", "")
    } else if p.starts_with("~/") {
        ("$HOME", &p[1..])
    } else {
        ("", p)
    };
    format!("\"{head}{}\"", rest.replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`"))
}

/// `s` inside double quotes for the machine's shell, with no expansion at all.
fn literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`").replace('$', "\\$")
}

/// The exit code as text.
fn code_text(c: Option<i32>) -> String {
    match c {
        Some(c) => c.to_string(),
        None => "signal".into(),
    }
}

/// What an ssh call gave.
#[derive(Debug)]
pub struct Reply {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// One ssh call to the machine with `script` as the remote command line and `stdin` as its input. The one place that touches the network.
pub fn ssh_run(ssh: &[&str], m: &Machine, script: &str, stdin: Vec<u8>, timeout: Duration) -> Result<Reply> {
    let mut child = Command::new(ssh[0])
        .args(&ssh[1..])
        .args(SSH_OPTS)
        .arg(&m.ssh)
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Other(format!("job run --on: cannot start {}: {e}", ssh[0])))?;
    let mut sin = child.stdin.take().expect("piped");
    let writer = std::thread::spawn(move || {
        // a closed pipe means the remote command stopped reading; its exit code and stderr tell why
        let r = sin.write_all(&stdin);
        drop(sin);
        r
    });
    let mut out = child.stdout.take().expect("piped");
    let mut errp = child.stderr.take().expect("piped");
    let ro = std::thread::spawn(move || {
        let mut v = Vec::new();
        out.read_to_end(&mut v).map(|_| v)
    });
    let re = std::thread::spawn(move || {
        let mut v = Vec::new();
        errp.read_to_end(&mut v).map(|_| v)
    });
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => return err(format!("job run --on: cannot wait for {}: {e}", ssh[0])),
        }
        if t0.elapsed() > timeout {
            child.kill().map_err(|e| Error::Other(format!("job run --on: cannot stop {}: {e}", ssh[0])))?;
            child.wait().map_err(|e| Error::Other(format!("job run --on: cannot wait for {}: {e}", ssh[0])))?;
            return err(format!("job run --on: the machine ({}) did not answer in time while the code was copied", m.ssh));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = ro.join().map_err(|_| Error::Other("job run --on: the ssh output reader panicked".into()))?.map_err(|e| Error::Other(format!("job run --on: cannot read ssh output: {e}")))?;
    let stderr = re.join().map_err(|_| Error::Other("job run --on: the ssh output reader panicked".into()))?.map_err(|e| Error::Other(format!("job run --on: cannot read ssh output: {e}")))?;
    match writer.join().map_err(|_| Error::Other("job run --on: the ssh input writer panicked".into()))? {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe && status.code() != Some(0) => {} // the remote command refused; its stderr says why
        Err(e) => return err(format!("job run --on: cannot send the code to {}: {e}", m.ssh)),
    }
    Ok(Reply { code: status.code(), stdout, stderr })
}

fn git_raw(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git").arg("-C").arg(cwd).args(args).output().map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))
}

fn git_out(cwd: &Path, args: &[&str]) -> Result<String> {
    let r = git_raw(cwd, args)?;
    if !r.status.success() {
        let why = String::from_utf8_lossy(&r.stderr).trim().to_string();
        return err(format!(
            "job run --on: git {} failed in {}: {}",
            args.join(" "),
            cwd.display(),
            if why.is_empty() { format!("exit {}", code_text(r.status.code())) } else { why }
        ));
    }
    Ok(String::from_utf8_lossy(&r.stdout).trim().to_string())
}

/// The full id of the commit to run (default HEAD of `cwd`'s repo); refused unless a remote branch contains it.
pub fn resolve_code(cwd: &Path, commit: Option<&str>) -> Result<String> {
    // fallback: no `--code` means the commit the job's repo is at (documented: default HEAD)
    let want = commit.unwrap_or("HEAD");
    let full = git_out(cwd, &["rev-parse", "--verify", &format!("{want}^{{commit}}")])?;
    if git_out(cwd, &["branch", "-r", "--contains", &full])?.is_empty() {
        return err(format!("job run --on: commit {} is not pushed (no remote branch contains it); push it first, or pass --code with a pushed commit", &full[..7]));
    }
    Ok(full)
}

/// Step 1 on the machine: do the code and environment folders exist; else which `h_*` folder is the newest, and at which commit.
const PROBE: &str = r#"set -e
R=__ROOT__; D="$R/h___SHORT__-__KEY__"; E="$R/env___KEY__"
echo "threads $(nproc)"; echo "code $D"; echo "env $E"
if [ -d "$D" ] && [ -d "$E" ]; then echo "exists 1"; __STATE__; exit 0; fi
base=$(ls -dt "$R"/h_*/ 2>/dev/null | grep -v '\.\(new\|tmp\)\.' | head -1 || true); base=${base%/}
[ -n "$base" ] || { echo "no h_* folder under $R to copy the environment from; make the first one by hand" >&2; exit 3; }
echo "base $base"
if [ -f "$base/.job_commit" ]; then echo "basecommit $(cat "$base/.job_commit")"; else echo "basecommit $(basename "$base" | sed 's/^h_//; s/-.*//')"; fi
"#;

/// The answer line on how the environment folder `$E` stands.
const ENV_STATE: &str = r#"if [ ! -f "$E/.ready" ]; then echo "state new"; elif [ -L "$E/.pixi" ]; then echo "state adopted $(readlink "$E/.pixi")"; else echo "state ready"; fi"#;

/// Step 2 on the machine: make the environment folder (the commit unpacked; its `.pixi` comes from the run's install) unless it is
/// there, then the code folder: the base folder without `results/` and `.pixi`, the commit unpacked over it, `.pixi` linked to the
/// environment's. Nothing already there is written to. With `ADOPT=1` (the base's commit has the same environment files) the base's
/// environment is linked instead of installing one, if every conda package installed in it is one `pixi.lock` lists.
const COPY: &str = r#"set -e
D=__CODE__; E=__ENV__; base=__BASE__; ADOPT=__ADOPT__
T="$D.tmp.$$"; U="$E.tmp.$$"; A="$D.tar.tmp.$$"; rm -rf "$T" "$U" "$A"; mkdir -p "$T" "$U"; trap 'rm -rf "$T" "$U" "$A"' EXIT
cat > "$A"
adopt() {
    P=$(cd "$base/.pixi" 2>/dev/null && pwd -P) || { echo "why $base has no environment"; return 0; }
    set -- "$P"/envs/default/conda-meta/*.json
    [ -f "$1" ] || { echo "why $P lists no installed conda packages to compare with pixi.lock"; return 0; }
    for j; do
        n=${j##*/}; n=${n%.json}
        grep -qF -e "/$n.conda" -e "/$n.tar.bz2" "$U/pixi.lock" || { echo "why $P holds $n, which pixi.lock does not list"; return 0; }
    done
    ln -s "$P" "$U/.pixi"; : > "$U/.ready"
}
if [ ! -d "$E" ]; then
    tar -x -C "$U" -f "$A"
    [ "$ADOPT" = 0 ] || adopt
    mv -T "$U" "$E" 2>/dev/null || [ -d "$E" ]
fi
if [ ! -d "$D" ]; then
    rsync -a --exclude=/results/ --exclude=/.pixi "$base"/ "$T"/
    tar -x -C "$T" -f "$A"
    echo __COMMIT__ > "$T/.job_commit"
    rm -rf "$T/.pixi"; ln -s "$E/.pixi" "$T/.pixi"
    mv -T "$T" "$D" 2>/dev/null || [ -d "$D" ]
fi
__STATE__
"#;

/// The hash that names the environment of `commit`: of `pixi.lock` and of `files`' contents there. A commit without `pixi.lock` is
/// refused.
fn env_key(cwd: &Path, commit: &str, files: &[&str]) -> Result<String> {
    let mut all = String::new();
    for f in std::iter::once(&"pixi.lock").chain(files) {
        let r = git_raw(cwd, &["rev-parse", "--verify", "-q", &format!("{commit}:{f}")])?;
        let id = match r.status.code() {
            Some(0) => String::from_utf8_lossy(&r.stdout).trim().to_string(),
            Some(1) if *f != "pixi.lock" => "absent".to_string(),
            Some(1) => return err(format!("job run --on: commit {} has no pixi.lock: commit it, the machine's environment is made from it", &commit[..7])),
            c => return err(format!("job run --on: git rev-parse {commit}:{f} failed (exit {})", code_text(c))),
        };
        all += &format!("{f} {id}\n");
    }
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))?;
    child.stdin.take().expect("piped").write_all(all.as_bytes()).map_err(|e| Error::Other(format!("job run --on: cannot write to git: {e}")))?;
    let out = child.wait_with_output().map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))?;
    if !out.status.success() || out.stdout.len() < 12 {
        return err("job run --on: git hash-object failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout[..12]).into_owned())
}

fn answer(r: &Reply, m: &Machine) -> Result<std::collections::HashMap<String, String>> {
    let e = String::from_utf8_lossy(&r.stderr).trim().to_string();
    if r.code != Some(0) {
        return err(format!(
            "job run --on: {}",
            if e.is_empty() { format!("the machine {} refused (exit {})", m.ssh, code_text(r.code)) } else { e }
        ));
    }
    Ok(String::from_utf8_lossy(&r.stdout).lines().filter_map(|l| l.split_once(' ')).map(|(k, v)| (k.to_string(), v.trim().to_string())).collect())
}

/// What [`prepare_code`] made or found on the machine.
#[derive(Debug)]
pub struct Prepared {
    /// The job's code folder there.
    pub code: String,
    /// The environment folder its `.pixi` links into.
    pub env: String,
    /// The machine's thread count.
    pub threads: u32,
    /// How the environment stands, for the start message.
    pub note: String,
}

/// Make the code folder of `commit` and its environment folder on the machine, each once (see the module's text). Refuses, naming the
/// cause, when one of `m.env_files` other than `pixi.toml` and `pixi.lock` differs between the newest `h_*` folder's commit and `commit`.
pub fn prepare_code(ssh: &[&str], m: &Machine, cwd: &Path, commit: &str) -> Result<Prepared> {
    let short = &commit[..7];
    let by_hand: Vec<&str> = m.env_files.iter().map(String::as_str).filter(|f| !ENV_FILES.contains(f)).collect();
    let key = env_key(cwd, commit, &by_hand)?;
    let probe = PROBE.replace("__STATE__", ENV_STATE).replace("__ROOT__", &remote_path(&m.root)).replace("__SHORT__", short).replace("__KEY__", &key);
    let got = answer(&ssh_run(ssh, m, &probe, Vec::new(), SSH_TIMEOUT)?, m)?;
    let need = |got: &std::collections::HashMap<String, String>, k: &str| {
        got.get(k).cloned().ok_or_else(|| Error::Other(format!("job run --on: unexpected answer from {}: no `{k}` line", m.ssh)))
    };
    let (code, env) = (need(&got, "code")?, need(&got, "env")?);
    let threads: u32 = need(&got, "threads")?.parse().map_err(|e| Error::Other(format!("job run --on: {} gave no thread count: {e}", m.ssh)))?;
    let done = |state: String, why: Option<&String>| {
        let how = match state.split_once(' ') {
            Some(("adopted", p)) => format!("uses {p}, installed before, nothing installed"),
            _ if state == "ready" => "installed before, reused".to_string(),
            _ => "not installed yet: the run installs it from pixi.lock (nothing built by hand elsewhere is in it)".to_string(),
        };
        // fallback: `why` is only sent when an older environment was looked at and not taken
        let why = why.map(|w| format!("; {w}")).unwrap_or_default();
        Prepared { code: code.clone(), env: env.clone(), threads, note: format!("environment {env}: {how}{why}") }
    };
    if got.contains_key("exists") {
        return Ok(done(need(&got, "state")?, None));
    }
    let (base, base_commit) = (need(&got, "base")?, need(&got, "basecommit")?);
    let base_full = git_out(cwd, &["rev-parse", "--verify", &format!("{base_commit}^{{commit}}")]).map_err(|e| {
        Error::Other(format!("job run --on: cannot tell whether the environment changed: the commit of {base} ({base_commit}) is not in this repo ({e})"))
    })?;
    let differs = |files: &[&str]| -> Result<Option<String>> {
        let mut args = vec!["diff", "--name-only", &base_full[..], commit, "--"];
        args.extend_from_slice(files);
        Ok(git_out(cwd, &args)?.lines().next().map(String::from))
    };
    if !by_hand.is_empty() {
        if let Some(f) = differs(&by_hand)? {
            return err(format!(
                "job run --on: environment changed: {f} differs between {base} (commit {}) and {short} (a new environment is a separate decision)",
                &base_full[..7]
            ));
        }
    }
    let adopt = differs(&["pixi.lock"])?.is_none();
    let tar = git_raw(cwd, &["archive", commit])?;
    if !tar.status.success() {
        return err(format!("job run --on: git archive {short} failed: {}", String::from_utf8_lossy(&tar.stderr).trim()));
    }
    let copy = COPY
        .replace("__STATE__", ENV_STATE)
        .replace("__CODE__", &sq(&code))
        .replace("__ENV__", &sq(&env))
        .replace("__BASE__", &sq(&base))
        .replace("__ADOPT__", if adopt { "1" } else { "0" })
        .replace("__COMMIT__", commit);
    let made = answer(&ssh_run(ssh, m, &copy, tar.stdout, SSH_TIMEOUT)?, m)?;
    Ok(done(need(&made, "state")?, made.get("why")))
}

/// The part of an `--on` job's command that names its run on the machine: the job's own ID, read from `$JOB_ID` on this PC.
/// `job reattach` replaces it with the ID of the run to follow.
pub const RUN_ID_PART: &str = "\"J=$JOB_ID; \"";

/// The machine's shell lines that set `W` (the project's working folder) and `D` (the run's folder, `W/.job/$J`).
fn run_dir_lines(m: &Machine, project: &str) -> String {
    format!("R={}; W=\"$R/{}\"; D=\"$W/.job/$J\"", remote_path(&m.root), literal(project))
}

/// The local command string of an `--on` job: one ssh call. A single word is shell text for the machine, several are one argv.
/// The remote script is single-quoted for the PC's shell, so `$HOME` and `~` expand on the machine only.
///
/// The command runs detached on the machine (its own session, `nohup`), writing its output to `D/log` and its exit code to `D/exit`,
/// so a lost link leaves it running (the UTS VPN ends every link after 10 h, 20 Dec 2026). The ssh call only follows `D/log` until the
/// run ends and exits with its code. A run already started in `D` is followed, not started again: that is how `job reattach` works.
/// A run that is gone without an exit-code file (killed, or the machine restarted) fails with that cause.
pub fn remote_command(m: &Machine, code_dir: &str, project: &str, threads: u32, words: &[String], nice: u32, asks: &Asks) -> String {
    let inner = if words.len() == 1 { format!("bash -c {}", sq(&words[0])) } else { words.iter().map(|w| word_q(w)).collect::<Vec<_>>().join(" ") };
    let mut vars: Vec<String> = THREAD_VARS.iter().map(|v| format!("{v}={threads}")).collect();
    // a value in double quotes: `$NAME` expands on the machine; `"`, `\\` and backquote are escaped
    // an env entry for a variable a limit sets is dropped (the runner says so in the log)
    let mut overridden: Vec<(String, &str)> = Vec::new();
    for (k, v) in &m.env {
        if m.limits.max_threads.is_some() && THREAD_VARS.contains(&k.as_str()) {
            overridden.push((k.clone(), "max_threads"));
            continue;
        }
        if m.limits.local_scratch && SCRATCH_VARS.contains(&k.as_str()) {
            overridden.push((k.clone(), "local_scratch"));
        }
        vars.push(format!("{k}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`")));
    }
    // the detached runner: `$1` is the run's folder; the exit code is written whole (renamed into place) once the command ends
    let run = format!("nice -n {nice} {} run --frozen --no-install --manifest-path \"$JOB_CODE/pixi.toml\" {inner}; c=$?", remote_path(&m.pixi));
    let (setup, checks) = limit_lines(m, asks, &overridden);
    let run = if checks.is_empty() { run } else { format!("if {}; then {run}; else c=$?; fi", checks.join(" && ")) };
    let runner = format!("{setup}{run}; echo $c > \"$1/exit.part\" && mv \"$1/exit.part\" \"$1/exit\"");
    let script = format!(
        "set -e; [ -n \"$J\" ] || {{ echo 'job run --on: no job ID for the run folder' >&2; exit 2; }}; {}; mkdir -p \"$W\"; cd \"$W\"; export JOB_CODE={}; export {}; \
         if [ ! -f \"$D/pid\" ]; then mkdir -p \"$D\"; setsid nohup bash -c {} job-run \"$D\" > \"$D/log\" 2>&1 < /dev/null & echo $! > \"$D/pid\"; \
         else echo \"### following the run already started in $D\"; fi; \
         tail -n +1 -F --pid=\"$(cat \"$D/pid\")\" \"$D/log\" 2>/dev/null || true; \
         if [ -f \"$D/exit\" ]; then exit \"$(cat \"$D/exit\")\"; fi; \
         echo \"### the run on this machine ended without writing its exit code ($D/exit): it was killed, or the machine restarted\" >&2; exit 1",
        run_dir_lines(m, project),
        remote_path(code_dir),
        vars.join(" "),
        sq(&runner),
    );
    let mut parts: Vec<String> = vec!["ssh".into()];
    parts.extend(SSH_OWN_OPTS.iter().map(|s| sq(s)));
    parts.push(sq(&m.ssh));
    parts.push(RUN_ID_PART.into());
    parts.push(sq(&script));
    parts.join(" ")
}

/// Whether an `--on` job's command lets pixi install: one registered before 25 Dec 2026.
pub fn reinstalls(cmd: &str) -> bool {
    cmd.contains(" run --frozen --manifest-path ")
}

/// The command of a job that follows the run of job `run_id` instead of starting its own: `cmd` (the original job's command) with its
/// run ID fixed. A command without [`RUN_ID_PART`] was registered before runs were detached, so its run cannot be found.
pub fn reattach_command(cmd: &str, run_id: &str) -> Result<String> {
    // a follower's own command already names the run: following it again is the same command (21 Dec 2026: refused before)
    let fixed = format!("'J={run_id}; '");
    if cmd.matches(&fixed).count() == 1 && cmd.matches(RUN_ID_PART).count() == 0 {
        return Ok(cmd.to_string());
    }
    if cmd.matches(RUN_ID_PART).count() != 1 || !run_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return err(format!("job reattach: {run_id} was started before cluster runs were detached (job 0.1.3), so its run on the machine cannot be followed"));
    }
    Ok(cmd.replacen(RUN_ID_PART, &format!("'J={run_id}; '"), 1))
}

/// Stop the detached run of job `run_id` on machine `m` (its whole process group); what the machine said, for the job's log.
pub fn stop_remote(ssh: &[&str], m: &Machine, project: &str, run_id: &str) -> Result<String> {
    let script = format!(
        "J={}; {}; if [ -f \"$D/exit\" ]; then echo \"the run had already ended\"; elif [ -f \"$D/pid\" ] && kill -TERM -- -\"$(cat \"$D/pid\")\" 2>/dev/null; then echo \"the run on the machine was stopped\"; else echo \"no running run found in $D\"; fi",
        sq(run_id),
        run_dir_lines(m, project)
    );
    let r = ssh_run(ssh, m, &script, Vec::new(), Duration::from_secs(60))?;
    if r.code != Some(0) {
        return err(format!("stopping the run on {} failed (ssh exit {}): {}", m.name, code_text(r.code), String::from_utf8_lossy(&r.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&r.stdout).trim().to_string())
}

/// Whether the `--on` job `me` may start among all job records `jobs`: it waits while another job runs on its machine, and until it is
/// first in line (by the time it joined the queue) among the machine's waiting jobs that do not `--share`.
pub fn queue_state(jobs: &[JobRecord], me: &JobRecord) -> (bool, Option<String>) {
    let on = me.str("on").expect("the runner asks for an --on job, whose record has `on`");
    let mine: Vec<&JobRecord> = jobs.iter().filter(|j| j.str("on") == Some(on) && j.id() != me.id()).collect();
    let busy: Vec<&str> = mine.iter().filter(|j| matches!(j.state(), "running" | "paused")).map(|j| j.id()).collect();
    // (time it joined the queue, id) of every exclusive job in line, `me` included
    let mut line: Vec<(f64, &str)> = Vec::new();
    for j in mine.iter().copied().chain(std::iter::once(me)) {
        if j.bool("share") != Some(true) && matches!(j.state(), "starting" | "waiting") {
            if let Some(q) = j.f64("queued_at").filter(|q| *q != 0.0) {
                line.push((q, j.id()));
            }
        }
    }
    line.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
    if !busy.is_empty() {
        return (false, Some(format!("waiting for {on}: running {}", busy.join(", "))));
    }
    match line.first() {
        Some((_, head)) if *head != me.id() => (false, Some(format!("waiting for {on}: queued behind {head}"))),
        _ => (true, None),
    }
}

/// In the job's runner: the machine's own queue (a `--share` job does not wait). Returns false if a stop arrived while waiting.
pub fn queue_wait(state: &State, be: &dyn Backend, id: &str, rec: &JobRecord, stopped: &dyn Fn() -> bool, pause: Duration) -> Result<bool> {
    // a follower of a run already on the machine (`job reattach`) adds no work there
    if rec.bool("share") == Some(true) || rec.str("reattach_of").is_some() {
        return Ok(true);
    }
    state.update_job(id, |r| {
        r.set("state", "waiting");
        r.set("queued_at", when::now());
    })?;
    loop {
        if stopped() {
            return Ok(false);
        }
        let mut jobs = all_jobs(state)?.jobs;
        reconcile(state, be, &mut jobs)?;
        let me = state.read_job(id)?;
        let (go, want) = queue_state(&jobs, &me);
        if me.str("note").map(String::from) != want {
            let note = match &want {
                Some(w) => Value::String(w.clone()),
                None => Value::Null,
            };
            state.update_job(id, |r| r.set("note", note.clone()))?;
        }
        if go {
            return Ok(true);
        }
        std::thread::sleep(pause);
    }
}

/// What the end of an `--on` job is after `--fetch`: the state and note to record, and the files fetched.
#[derive(Debug, PartialEq)]
pub struct Ended {
    pub state: String,
    pub note: Option<String>,
    pub fetched: Option<Vec<String>>,
}

/// After a run: only one that ended `done` is fetched; a failed fetch makes the job `failed`, with the cause. The names of the files
/// fetched are written at the end of `log`. `machines`: the machine list file and the `never_on` names.
pub fn fetch_if_done(ssh: &[&str], rsync: &[&str], machines: (&Path, &[String]), rec: &JobRecord, state: &str, note: Option<String>, log: &mut dyn Write) -> Ended {
    let patterns: Vec<String> = match rec.get("fetch").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        // fallback: a record without --fetch has no patterns to fetch
        None => Vec::new(),
    };
    let on_name = rec.str("on").unwrap_or("?"); // fallback: message text only; a fetching record always has `on`
    if state != "done" || patterns.is_empty() {
        return Ended { state: state.into(), note, fetched: None };
    }
    match fetch_results(ssh, rsync, machines, rec, &patterns, log) {
        Ok(files) => Ended { state: state.into(), note, fetched: Some(files) },
        Err(e) => Ended { state: "failed".into(), note: Some(format!("fetch from {} failed: {e}", on_name)), fetched: None },
    }
}

/// rsync `<code_dir>/results/GLOB` from the machine to `--fetch-to` (default `results/` of the job's cwd) for each pattern; the files
/// fetched, named at the end of `log`.
fn fetch_results(ssh: &[&str], rsync: &[&str], machines: (&Path, &[String]), rec: &JobRecord, patterns: &[String], log: &mut dyn Write) -> Result<Vec<String>> {
    let on = rec.str("on").ok_or_else(|| Error::Record(format!("{}: --fetch without `on`", rec.id())))?;
    let m = machine_for(machines.0, machines.1, on)?;
    let code_dir = rec.str("code_dir").ok_or_else(|| Error::Record(format!("{}: --fetch without `code_dir`", rec.id())))?;
    let cwd = rec.str("cwd").ok_or_else(|| Error::Record(format!("{}: no `cwd`", rec.id())))?;
    let dest: PathBuf = match rec.str("fetch_to").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => Path::new(cwd).join("results"),
    };
    std::fs::create_dir_all(&dest).map_err(|e| Error::io("create", &dest, e))?;
    let e_arg = ssh.iter().chain(SSH_OWN_OPTS.iter()).map(|s| sq(s)).collect::<Vec<_>>().join(" ");
    let mut got: Vec<String> = Vec::new();
    for g in patterns {
        let r = Command::new(rsync[0])
            .args(&rsync[1..])
            .args(["-a", "--out-format=%n", "-e", &e_arg])
            .arg(format!("{}:{code_dir}/results/{g}", m.ssh))
            .arg(format!("{}/", dest.display()))
            .output()
            .map_err(|e| Error::Other(format!("cannot start {}: {e}", rsync[0])))?;
        if !r.status.success() {
            let tail: Vec<char> = String::from_utf8_lossy(&r.stderr).trim().chars().collect();
            let tail: String = tail[tail.len().saturating_sub(300)..].iter().collect();
            return err(format!("fetch of {g:?} from {on} failed (rsync exit {}): {tail}", code_text(r.status.code())));
        }
        got.extend(String::from_utf8_lossy(&r.stdout).lines().filter(|n| !n.trim().is_empty() && !n.ends_with('/')).map(String::from));
    }
    writeln!(log, "### fetched {} file(s) into {}: {}", got.len(), dest.display(), got.join(", ")).map_err(|e| Error::Other(format!("cannot write the log: {e}")))?;
    Ok(got)
}

#[cfg(test)]
mod tests {
    fn banned() -> Vec<String> {
        vec!["Banned1".to_string()]
    }

    use super::*;
    use crate::core::testutil::scratch;
    use std::os::unix::fs::PermissionsExt;

    /// A machine whose pixi runs the command as given, and a shell runner that calls the stand-in ssh; for the detached-run tests.
    fn detached_fx(name: &str) -> (Fx, Machine, PathBuf, impl Fn(&str, &str) -> std::process::Output) {
        let f = fx(name);
        let remote = f.dir.join("remote_home");
        fake_ssh(&f.dir, "remote", &remote);
        let m = Machine { ssh: "remote".into(), ..f.machine() };
        std::fs::create_dir_all(remote.join(".pixi/bin")).unwrap();
        std::fs::write(remote.join(".pixi/bin/pixi"), "#!/bin/bash\nshift 5\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(remote.join(".pixi/bin/pixi"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrap = format!("ssh() {{ bash {} \"$@\"; }}; ", f.ssh.display());
        let run = move |cmd: &str, id: &str| Command::new("bash").arg("-c").arg(format!("{wrap}{cmd}")).env("JOB_ID", id).output().unwrap();
        (f, m, remote, run)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_lost_link_leaves_the_run_going_and_reattaching_follows_it_to_its_exit_code() {
        let (_f, m, remote, run) = detached_fx("on_detach");
        let id = "1220-102800-aaaa";
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &["echo first; sleep 2; echo second; exit 3".into()], 5, &Asks::default());
        // the link drops after 0.5 s: the local ssh call and its follower are killed, the run on the machine is not
        let lost = run(&format!("export -f ssh; setsid bash -c {} & p=$!; sleep 0.5; kill -KILL -- -$p; wait", sq(&cmd)), id);
        assert_ne!(lost.status.code(), Some(3));
        let d = remote.join("w/proj/.job").join(id);
        assert!(d.join("pid").exists() && !d.join("exit").exists(), "the run is still going: {}{}", String::from_utf8_lossy(&lost.stdout), String::from_utf8_lossy(&lost.stderr));
        // a new job follows the same run: its whole log, then its exit code
        let again = reattach_command(&cmd, id).unwrap();
        let r = run(&again, "1220-110000-bbbb");
        let out = String::from_utf8_lossy(&r.stdout).to_string();
        assert_eq!(r.status.code(), Some(3), "{out}{}", String::from_utf8_lossy(&r.stderr));
        assert!(out.contains("following the run already started") && out.contains("first\nsecond"), "{out}");
        assert_eq!(std::fs::read_to_string(d.join("exit")).unwrap().trim(), "3");
        assert!(!remote.join("w/proj/.job/1220-110000-bbbb").exists(), "the follower starts no run of its own");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_run_gone_without_its_exit_code_fails_with_that_cause_and_a_stop_ends_the_run_on_the_machine() {
        let (f, m, remote, run) = detached_fx("on_gone");
        let id = "1220-102800-cccc";
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &["sleep 30".into()], 5, &Asks::default());
        let _ = run(&format!("export -f ssh; setsid bash -c {} & p=$!; sleep 0.5; kill -KILL -- -$p; wait", sq(&cmd)), id);
        let d = remote.join("w/proj/.job").join(id);
        let pid: i32 = std::fs::read_to_string(d.join("pid")).unwrap().trim().parse().unwrap();
        let alive = |p: i32| std::path::Path::new(&format!("/proc/{p}")).exists();
        assert!(alive(pid));
        let ssh = f.ssh();
        assert_eq!(stop_remote(&ssh, &m, "proj", id).unwrap(), "the run on the machine was stopped");
        for _ in 0..50 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!alive(pid), "the stop ends the run on the machine");
        let r = run(&reattach_command(&cmd, id).unwrap(), "1220-110000-dddd");
        assert_eq!(r.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&r.stderr).contains("ended without writing its exit code"));
        assert_eq!(stop_remote(&ssh, &m, "proj", "1220-000000-none").unwrap(), format!("no running run found in {}/w/proj/.job/1220-000000-none", remote.display()));
    }

    #[test]
    fn a_follower_can_be_reattached_again() {
        let first = format!("ssh node1 {RUN_ID_PART}'run'");
        let follower = reattach_command(&first, "1221-173917-5e74").unwrap();
        assert_eq!(reattach_command(&follower, "1221-173917-5e74").unwrap(), follower);
        assert!(reattach_command(&follower, "1221-000000-other").is_err(), "a follower of one run cannot follow another");
    }

    #[test]
    fn a_command_from_before_detached_runs_cannot_be_reattached() {
        let e = reattach_command("ssh -o BatchMode=yes node1 'exec nice -n 5 pixi run x'", "1220-045904-022e").unwrap_err().to_string();
        assert!(e.contains("before cluster runs were detached"), "{e}");
    }

    fn sh(cwd: &Path, prog: &str, args: &[&str]) -> String {
        let o = Command::new(prog).args(args).current_dir(cwd).output().unwrap();
        assert!(o.status.success(), "{prog} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// A stand-in `ssh [opts] ALIAS SCRIPT`, run as `bash <file>` (a file that is only read cannot hit "text file busy" when another test
    /// forks): the file `homes/ALIAS` next to it holds the made-up machine's HOME, and SCRIPT runs here under that HOME, as the machine would.
    fn fake_ssh(dir: &Path, alias: &str, home: &Path) -> PathBuf {
        std::fs::create_dir_all(dir.join("homes")).unwrap();
        std::fs::write(dir.join("homes").join(alias), home.display().to_string()).unwrap();
        let p = dir.join("fake_ssh.sh");
        std::fs::write(&p, "while [ \"$1\" = -o ]; do shift 2; done\nexport HOME=\"$(cat \"$(dirname \"$0\")/homes/$1\")\"; shift\nexec bash -c \"$*\"\n").unwrap();
        p
    }

    struct Fx {
        dir: PathBuf,
        home: PathBuf,
        repo: PathBuf,
        cfg: PathBuf,
        ssh: PathBuf,
        pushed: String,
    }

    /// A temporary home, a machine list with one machine (`node1`, root `~/w`), and a repo with one pushed commit.
    fn fx(name: &str) -> Fx {
        let dir = scratch(name);
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("w")).unwrap();
        let cfg = dir.join("machines.toml");
        std::fs::write(&cfg, "[node1]\nssh = \"node1\"\nroot = \"~/w\"\n").unwrap();
        let (bare, repo) = (dir.join("bare.git"), dir.join("proj"));
        sh(&dir, "git", &["init", "-q", "--bare", bare.to_str().unwrap()]);
        sh(&dir, "git", &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        for (k, v) in [("user.email", "t@t"), ("user.name", "t")] {
            sh(&repo, "git", &["config", k, v]);
        }
        std::fs::write(repo.join("pixi.toml"), "env one\n").unwrap();
        std::fs::write(repo.join("pixi.lock"), "lock one\n").unwrap();
        std::fs::write(repo.join("run.py"), "print(1)\n").unwrap();
        sh(&repo, "git", &["add", "-A"]);
        sh(&repo, "git", &["commit", "-qm", "one"]);
        sh(&repo, "git", &["remote", "add", "origin", bare.to_str().unwrap()]);
        sh(&repo, "git", &["push", "-q", "origin", "main"]);
        let pushed = sh(&repo, "git", &["rev-parse", "HEAD"]);
        let ssh = fake_ssh(&dir, "node1", &home);
        Fx { dir, home, repo, cfg, ssh, pushed }
    }

    impl Fx {
        #[cfg(target_os = "linux")]
        fn commit(&self, file: &str, text: &str) -> String {
            std::fs::write(self.repo.join(file), text).unwrap();
            sh(&self.repo, "git", &["add", "-A"]);
            sh(&self.repo, "git", &["commit", "-qm", text]);
            sh(&self.repo, "git", &["rev-parse", "HEAD"])
        }

        /// The stand-in ssh as a command: `bash <file>`.
        fn ssh(&self) -> [&str; 2] {
            ["bash", self.ssh.to_str().unwrap()]
        }

        fn machine(&self) -> Machine {
            machine_for(&self.cfg, &[], "node1").unwrap()
        }

        fn prep(&self, commit: &str) -> Result<(String, u32)> {
            self.prepared(commit).map(|p| (p.code, p.threads))
        }

        fn prepared(&self, commit: &str) -> Result<Prepared> {
            prepare_code(&self.ssh(), &self.machine(), &self.repo, commit)
        }

        /// A hand-made `h_base` folder on the machine at the pushed commit.
        #[cfg(target_os = "linux")]
        fn base(&self) -> PathBuf {
            let base = self.home.join("w/h_base");
            std::fs::create_dir_all(base.join("results")).unwrap();
            std::fs::write(base.join("results/old.json"), "{}").unwrap();
            std::fs::write(base.join("pixi.toml"), "env one\n").unwrap();
            std::fs::write(base.join("run.py"), "old\n").unwrap();
            std::fs::write(base.join("built.so"), "compiled\n").unwrap();
            std::fs::write(base.join(".job_commit"), format!("{}\n", self.pushed)).unwrap();
            let shared = self.dir.join("shared_env");
            std::fs::create_dir_all(&shared).unwrap();
            std::os::unix::fs::symlink(&shared, base.join(".pixi")).unwrap();
            base
        }
    }

    fn text(e: Result<impl std::fmt::Debug>) -> String {
        e.unwrap_err().to_string()
    }

    #[test]
    fn unknown_machine_refused_with_the_known_names() {
        let f = fx("on_unknown");
        assert!(text(machine_for(&f.cfg, &banned(), "nowhere")).contains("unknown machine \"nowhere\"; known: node1"));
    }

    #[test]
    fn a_never_on_machine_is_refused_by_name_and_in_the_machine_list() {
        let f = fx("on_banned");
        assert!(text(machine_for(&f.cfg, &banned(), "banned1")).contains("never allowed"));
        std::fs::write(&f.cfg, "[banned1]\nssh = \"banned1\"\nroot = \"~/w\"\n").unwrap();
        assert!(text(machine_for(&f.cfg, &banned(), "node1")).contains("never allowed"));
        std::fs::write(&f.cfg, "[head]\nssh = \"Banned1\"\nroot = \"~/w\"\n").unwrap();
        assert!(text(load_machines(&f.cfg, &banned())).contains("never allowed"));
    }

    #[test]
    fn missing_or_incomplete_config_is_an_error_not_an_empty_list() {
        let f = fx("on_config");
        std::fs::remove_file(&f.cfg).unwrap();
        assert!(text(load_machines(&f.cfg, &banned())).contains("no machine list"));
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\n").unwrap();
        assert!(text(load_machines(&f.cfg, &banned())).contains("needs `ssh` (the alias) and `root`"));
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\nroot = \"~/w\"\nenv_files = [\"pixi.toml\", \"extra_env\"]\n").unwrap();
        assert_eq!(f.machine().env_files, ["pixi.toml", "extra_env"]);
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\nroot = \"~/w\"\nenv = { B = \"2\", A = \"1\" }\n").unwrap();
        assert_eq!(f.machine().env, [("A".to_string(), "1".to_string()), ("B".into(), "2".into())]);
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\nroot = \"~/w\"\nenv = { \"a-b\" = \"1\" }\n").unwrap();
        assert!(text(load_machines(&f.cfg, &banned())).contains("`env` must map NAMES"));
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn unpushed_commit_refused_and_pushed_accepted() {
        let f = fx("on_pushed");
        let local = f.commit("run.py", "print(2)\n");
        assert!(text(resolve_code(&f.repo, None)).contains(&format!("commit {} is not pushed", &local[..7])));
        assert_eq!(resolve_code(&f.repo, Some(&f.pushed[..7])).unwrap(), f.pushed);
        // a folder in no repository (the scratch folders lie inside this one)
        let bare = PathBuf::from(format!("/dev/shm/jobrs-on-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&bare).unwrap();
        let e = text(resolve_code(&bare, None));
        std::fs::remove_dir_all(&bare).unwrap();
        assert!(e.contains("git rev-parse"), "{e}");
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn copy_from_the_newest_h_folder_without_results_keeps_the_pixi_link_and_unpacks_the_commit() {
        let f = fx("on_copy");
        let base = f.base();
        let (code, threads) = f.prep(&f.pushed).unwrap();
        let d = PathBuf::from(&code);
        let name = d.file_name().unwrap().to_str().unwrap().to_string();
        assert!(d.parent() == Some(&f.home.join("w")) && name.starts_with(&format!("h_{}-", &f.pushed[..7])), "{name}");
        assert_eq!(std::fs::read_to_string(d.join("run.py")).unwrap(), "print(1)\n", "the commit over the copy");
        assert_eq!(std::fs::read_to_string(d.join("built.so")).unwrap(), "compiled\n", "the copy's other files stay");
        let env = f.home.join("w").join(format!("env_{}", name.split_once('-').unwrap().1));
        assert_eq!(std::fs::read_link(d.join(".pixi")).unwrap(), env.join(".pixi"), "linked to the environment of its lock");
        assert!(!env.join(".ready").exists(), "the base's environment has nothing installed to take: the run installs one");
        assert!(!d.join("results").exists(), "results/ is not copied");
        assert_eq!(std::fs::read_to_string(d.join(".job_commit")).unwrap().trim(), f.pushed);
        assert!(threads >= 1);
        assert!(base.join("results/old.json").exists(), "the base folder is untouched");
        assert_eq!(f.prep(&f.pushed).unwrap().0, code, "a second run reuses the folder");
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn base_folder_without_a_commit_file_is_read_from_its_name() {
        let f = fx("on_basename");
        let base = f.home.join(format!("w/h_{}", &f.pushed[..7]));
        std::fs::create_dir_all(&base).unwrap();
        let next = f.commit("run.py", "print(2)\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let (code, _) = f.prep(&next).unwrap();
        assert!(Path::new(&code).join("run.py").exists());
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn the_environment_follows_the_lock_not_the_manifest_or_the_commit() {
        let f = fx("on_env");
        f.base();
        let one = f.prepared(&f.pushed).unwrap();
        let manifest = f.commit("pixi.toml", "env one, a new task\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let same = f.prepared(&manifest).unwrap();
        assert!(same.env == one.env && same.code != one.code, "{same:?} {one:?}");
        let lock = f.commit("pixi.lock", "lock two\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        assert_ne!(f.prepared(&lock).unwrap().env, one.env);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_hand_made_environment_is_taken_only_when_it_holds_what_the_lock_lists() {
        for (installed, taken) in [("numpy-2.3.0-h1_0", true), ("numpy-1.0.0-h1_0", false)] {
            let f = fx(&format!("on_adopt_{taken}"));
            let lock = f.commit("pixi.lock", "- conda: https://x/linux-64/numpy-2.3.0-h1_0.conda\n");
            sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
            let base = f.base();
            std::fs::write(base.join(".job_commit"), format!("{lock}\n")).unwrap();
            let meta = f.dir.join("shared_env/envs/default/conda-meta");
            std::fs::create_dir_all(&meta).unwrap();
            std::fs::write(meta.join(format!("{installed}.json")), "{}").unwrap();
            let p = f.prepared(&lock).unwrap();
            let env = Path::new(&p.env);
            assert_eq!(env.join(".ready").exists(), taken, "{p:?}");
            if taken {
                assert_eq!(std::fs::read_link(env.join(".pixi")).unwrap(), std::fs::canonicalize(f.dir.join("shared_env")).unwrap());
                assert!(p.note.contains("nothing installed"), "{}", p.note);
            } else {
                assert!(!env.join(".pixi").exists() && p.note.contains(installed), "{}", p.note);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_commit_without_pixi_lock_is_refused() {
        let f = fx("on_nolock");
        f.base();
        std::fs::remove_file(f.repo.join("pixi.lock")).unwrap();
        let bare = f.commit("run.py", "print(4)\n");
        assert!(text(f.prep(&bare)).contains("has no pixi.lock"));
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_change_in_the_compiled_extension_folder_is_refused_when_the_config_names_it() {
        let f = fx("on_ext");
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\nroot = \"~/w\"\nenv_files = [\"pixi.toml\", \"pixi.lock\", \"extra_env\"]\n").unwrap();
        std::fs::create_dir_all(f.repo.join("extra_env")).unwrap();
        std::fs::write(f.repo.join("extra_env/lib.rs"), "a\n").unwrap();
        sh(&f.repo, "git", &["add", "-A"]);
        sh(&f.repo, "git", &["commit", "-qm", "ext"]);
        let at = sh(&f.repo, "git", &["rev-parse", "HEAD"]);
        let base = f.base();
        std::fs::write(base.join(".job_commit"), format!("{at}\n")).unwrap();
        let same = f.commit("run.py", "print(3)\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        assert!(f.prep(&same).is_ok(), "a change outside the listed paths passes");
        let changed = f.commit("extra_env/lib.rs", "b\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        // the newest folder is now h_<same>, at commit `same`
        assert!(text(f.prep(&changed)).contains("environment changed: extra_env/lib.rs differs between"));
    }

    #[test]
    fn no_h_folder_to_copy_is_refused() {
        let f = fx("on_nobase");
        assert!(text(f.prep(&f.pushed)).contains("no h_* folder"));
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_base_commit_that_is_not_in_the_repo_is_refused_not_guessed() {
        let f = fx("on_unknownbase");
        std::fs::create_dir_all(f.home.join("w/h_deadbee")).unwrap();
        assert!(text(f.prep(&f.pushed)).contains("cannot tell whether the environment changed"));
    }

    #[test]
    fn home_and_tilde_expand_on_the_machine_only_and_quotes_survive() {
        let f = fx("on_quote");
        let remote = f.dir.join("remote_home");
        fake_ssh(&f.dir, "remote", &remote);
        let m = Machine { ssh: "remote".into(), ..f.machine() };
        std::fs::create_dir_all(remote.join(".pixi/bin")).unwrap();
        // the machine's pixi
        let pixi = remote.join("pixi.sh");
        std::fs::write(&pixi, "[ \"$1 $2 $3 $4\" = \"run --frozen --no-install --manifest-path\" ] || exit 9\nshift 5\nexec \"$@\"\n").unwrap();
        std::fs::write(remote.join(".pixi/bin/pixi"), format!("#!/bin/bash\nexec bash {} \"$@\"\n", pixi.display())).unwrap();
        let wrap = format!("ssh() {{ bash {} \"$@\"; }}; ", f.ssh.display());
        let n = std::cell::Cell::new(0);
        // each call is a job of its own, with its own run folder
        let run = |cmd: &str| {
            n.set(n.get() + 1);
            Command::new("bash").arg("-c").arg(format!("{wrap}{cmd}")).env("JOB_ID", format!("1220-000000-{:04}", n.get())).output().unwrap()
        };
        std::fs::set_permissions(remote.join(".pixi/bin/pixi"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 12, &["echo $HOME $JOB_CODE $OMP_NUM_THREADS; pwd; echo \"it's here\"".into()], 5, &Asks::default());
        let r = run(&cmd);
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let out = String::from_utf8_lossy(&r.stdout).to_string();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], format!("{} {}/w/h_abc 12", remote.display(), remote.display()));
        assert_eq!(lines[1], format!("{}/w/proj", remote.display()));
        assert_eq!(lines[2], "it's here");
        assert!(!cmd.contains(&std::env::var("HOME").unwrap()), "nothing of the PC's home goes to the machine");
        let argv = remote_command(&m, "~/w/h_abc", "proj", 4, &["python".into(), "-c".into(), "print('a b')".into()], 5, &Asks::default());
        let r = run(&argv.replacen("python", "echo", 1));
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), "-c print('a b')", "{}", String::from_utf8_lossy(&r.stderr));
        // the script has the options of cluster_status.py and the nice level
        // its own connection, never another job's shared one, and the nice level
        assert!(cmd.contains("ControlPath=none") && !cmd.contains("ControlMaster=auto") && cmd.contains("nice -n 5"));
        // $JOB_CODE and $HOME in a word expand on the machine; other `$` text stays literal
        let r = run(&remote_command(&m, "~/w/h_abc", "proj", 4, &["echo".into(), "$JOB_CODE/a.py".into(), "${HOME}|$JOB_CODEX|$PATHX|it's".into()], 5, &Asks::default()));
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), format!("{0}/w/h_abc/a.py {0}|$JOB_CODEX|$PATHX|it's", remote.display()), "{}", String::from_utf8_lossy(&r.stderr));
        assert_eq!(word_q("$JOB_CODE"), "\"$JOB_CODE\"");
        assert_eq!(word_q(""), "''");
        // the machine's `env` table: exported before the command, `$NAME` expanded on the machine, quotes kept literal
        let me = Machine { env: vec![("PIXI_CACHE_DIR".into(), "/tmp/pc-$HOME".into()), ("Q".into(), "a \"b\" `c`".into())], ..m.clone() };
        let r = run(&remote_command(&me, "~/w/h_abc", "proj", 4, &["echo \"$PIXI_CACHE_DIR|$Q\"".into()], 5, &Asks::default()));
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), format!("/tmp/pc-{}|a \"b\" `c`", remote.display()), "{}", String::from_utf8_lossy(&r.stderr));
    }

    fn limited(f: &Fx, keys: &str) -> Result<Machine> {
        std::fs::write(&f.cfg, format!("[node1]\nssh = \"node1\"\nroot = \"~/w\"\n{keys}\n")).unwrap();
        machine_for(&f.cfg, &[], "node1")
    }

    #[test]
    fn each_limit_key_is_read_and_a_wrong_type_is_refused_naming_it() {
        let f = fx("on_limits");
        assert_eq!(limited(&f, "").unwrap().limits, Limits::default());
        let all = "gpu_only = true\nmax_threads = 8\ngpu_pick = true\ngpu_mem_gb = 12\nlocal_scratch = true\nmin_free_gb = 50";
        let l = limited(&f, all).unwrap().limits;
        // 12 GB = 12 x 1024 MiB
        assert_eq!(l, Limits { gpu_only: true, max_threads: Some(8), gpu_pick: Some(Mib(12288)), local_scratch: true, min_free_gb: Some(50.0) });
        assert_eq!(limited(&f, "gpu_pick = true").unwrap().limits.gpu_pick, Some(Mib(8192)), "the default is 8 GB");
        for (keys, key) in [
            ("gpu_only = \"yes\"", "gpu_only"),
            ("max_threads = \"8\"", "max_threads"),
            ("max_threads = 0", "max_threads"),
            ("gpu_pick = 1", "gpu_pick"),
            ("gpu_pick = true\ngpu_mem_gb = \"8\"", "gpu_mem_gb"),
            ("gpu_pick = true\ngpu_mem_gb = -1", "gpu_mem_gb"),
            ("gpu_mem_gb = 8", "gpu_mem_gb"),
            ("local_scratch = \"true\"", "local_scratch"),
            ("min_free_gb = true", "min_free_gb"),
        ] {
            let e = text(limited(&f, keys));
            assert!(e.contains(&format!("`{key}`")) && e.contains("node1"), "{keys}: {e}");
        }
    }

    #[test]
    fn a_job_is_refused_by_gpu_only_and_max_threads_and_gpu_mem_needs_gpu_pick() {
        let f = fx("on_asks");
        let m = limited(&f, "gpu_only = true\nmax_threads = 8").unwrap();
        assert_eq!(text(check_asks(&m, false, None, None)), "job run: machine node1 takes only GPU jobs (gpu_only): add --gpu");
        assert_eq!(check_asks(&m, true, None, Some(8)).unwrap(), None);
        let e = text(check_asks(&m, true, None, Some(9)));
        assert!(e.contains("--threads 9") && e.contains("max_threads = 8"), "{e}");
        assert!(text(check_asks(&m, true, Some("4"), None)).contains("gpu_pick"));
        // min(probed, max_threads), and an explicit --threads under it is kept
        assert_eq!((threads_for(&m, 64, None), threads_for(&m, 4, None), threads_for(&m, 64, Some(2))), (8, 4, 2));
        let plain = limited(&f, "").unwrap();
        assert_eq!(threads_for(&plain, 64, None), 32, "without the key: half the machine's threads, as before");
        assert!(text(check_asks(&plain, true, None, None)).contains("--gpu is the PC's GPU queue"));
        let p = limited(&f, "gpu_pick = true\ngpu_mem_gb = 10").unwrap();
        assert_eq!(check_asks(&p, true, None, None).unwrap(), Some(Mib(10240)));
        assert_eq!(check_asks(&p, true, Some("1.5"), None).unwrap(), Some(Mib(1536)));
        assert_eq!(check_asks(&p, false, None, None).unwrap(), None, "a CPU job picks no GPU");
        assert!(text(check_asks(&p, false, Some("4"), None)).contains("--gpu-mem"));
        for bad in ["0", "-2", "much", "nan", "inf"] {
            assert!(text(check_asks(&p, true, Some(bad), None)).contains("--gpu-mem"), "{bad}");
        }
    }

    /// The command of a machine with none of the limit keys is, byte for byte, the one built before the keys existed (captured from
    /// that code).
    #[test]
    fn a_machine_without_limit_keys_gives_the_same_command_as_before() {
        let m = Machine { name: "node1".into(), ssh: "node1".into(), root: "~/w".into(), pixi: "~/.pixi/bin/pixi".into(), env_files: vec![], env: vec![("Q".into(), "a$HOME".into())], limits: Limits::default() };
        let got = remote_command(&m, "~/w/h_abc", "proj", 4, &["python".into(), "run.py".into()], 5, &Asks { disk: Some(1 << 40), ..Asks::default() });
        assert_eq!(got, r####"ssh -o BatchMode=yes -o ConnectTimeout=8 -o ControlMaster=no -o ControlPath=none node1 "J=$JOB_ID; " 'set -e; [ -n "$J" ] || { echo '"'"'job run --on: no job ID for the run folder'"'"' >&2; exit 2; }; R="$HOME/w"; W="$R/proj"; D="$W/.job/$J"; mkdir -p "$W"; cd "$W"; export JOB_CODE="$HOME/w/h_abc"; export OMP_NUM_THREADS=4 MKL_NUM_THREADS=4 OPENBLAS_NUM_THREADS=4 RAYON_NUM_THREADS=4 NUMBA_NUM_THREADS=4 POLARS_MAX_THREADS=4 JOB_THREADS=4 Q="a$HOME"; if [ ! -f "$D/pid" ]; then mkdir -p "$D"; setsid nohup bash -c '"'"'nice -n 5 "$HOME/.pixi/bin/pixi" run --frozen --no-install --manifest-path "$JOB_CODE/pixi.toml" python run.py; c=$?; echo $c > "$1/exit.part" && mv "$1/exit.part" "$1/exit"'"'"' job-run "$D" > "$D/log" 2>&1 < /dev/null & echo $! > "$D/pid"; else echo "### following the run already started in $D"; fi; tail -n +1 -F --pid="$(cat "$D/pid")" "$D/log" 2>/dev/null || true; if [ -f "$D/exit" ]; then exit "$(cat "$D/exit")"; fi; echo "### the run on this machine ended without writing its exit code ($D/exit): it was killed, or the machine restarted" >&2; exit 1'"####);
    }

    fn all_limits() -> Limits {
        Limits { gpu_only: true, max_threads: Some(8), gpu_pick: Some(Mib(8192)), local_scratch: true, min_free_gb: Some(50.0) }
    }

    #[test]
    fn the_command_of_a_limited_machine_carries_the_threads_scratch_trap_disk_check_and_gpu_pick() {
        let f = fx("on_carry");
        let env = vec![("TMPDIR".into(), "/shared/tmp".into()), ("OMP_NUM_THREADS".into(), "64".into()), ("KEEP".into(), "1".into())];
        let m = Machine { limits: all_limits(), env, ..f.machine() };
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 8, &["true".into()], 5, &Asks { pick: Some(Mib(8192)), ..Asks::default() });
        for want in ["OMP_NUM_THREADS=8 ", "JOB_THREADS=8", "KEEP=\"1\"", "-job-${1##*/}", "XDG_CACHE_HOME=", "PIXI_CACHE_DIR=", "trap ", "df -Pk", "52428800", "job_gpu_pick 8192"] {
            assert!(cmd.contains(want), "{want}: {cmd}");
        }
        assert!(!cmd.contains("OMP_NUM_THREADS=\"64\""), "max_threads wins over the env table: {cmd}");
    }

    /// Run `cmd` on a stand-in machine whose PATH starts with `bin`; (exit code, output).
    #[cfg(target_os = "linux")]
    fn run_limited(name: &str, limits: Limits, env: Vec<(String, String)>, asks: Asks<'_>, fakes: &[(&str, &str)], script: &str) -> (Option<i32>, String, String) {
        let (f, m, _remote, run) = detached_fx(name);
        let bin = fake_bin(&f.dir, fakes);
        let m = Machine { limits, env, ..m };
        let id = format!("1225-{}-{name}", std::process::id());
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &[script.into()], 5, &asks);
        let o = run(&format!("export PATH={}:\"$PATH\"; {cmd}", sq(&bin.display().to_string())), &id);
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr), id)
    }

    fn fake_bin(dir: &Path, fakes: &[(&str, &str)]) -> PathBuf {
        let bin = dir.join("fakebin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, body) in fakes {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_scratch_is_used_overrides_the_env_table_and_is_removed_after_a_failed_run_too() {
        let l = Limits { local_scratch: true, ..Limits::default() };
        let env = vec![("TMPDIR".into(), "/shared/tmp".into())];
        let script = "echo \"at=$TMPDIR $XDG_CACHE_HOME $PIXI_CACHE_DIR\"; test -d \"$TMPDIR\" && echo made; touch \"$TMPDIR/x\"; exit 7";
        let (code, out, id) = run_limited("scratch", l, env, Asks::default(), &[], script);
        let user = sh(Path::new("/"), "id", &["-un"]);
        let dir = format!("/tmp/{user}-job-{id}");
        assert_eq!(code, Some(7), "{out}");
        assert!(out.contains(&format!("at={dir} {dir} {dir}\nmade")), "{out}");
        assert!(out.contains("overrides the machine's env entry TMPDIR"), "{out}");
        assert!(!Path::new(&dir).exists(), "removed at the end");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn too_little_free_disk_refuses_with_both_numbers_and_the_command_does_not_run() {
        // df's POSIX layout: 1024-blocks, Used, Available. 20971520 KiB = 20 GB free
        let df = [("df", "echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'; echo 'x 100 1 20971520 1% /'")];
        let l = Limits { min_free_gb: Some(50.0), ..Limits::default() };
        let (code, out, _) = run_limited("df_min", l.clone(), vec![], Asks::default(), &df, "echo ran");
        assert_eq!(code, Some(3), "{out}");
        assert!(out.contains("20.0 GB free") && out.contains("min_free_gb = 50 GB") && !out.contains("ran\n"), "{out}");
        let l10 = Limits { min_free_gb: Some(10.0), ..Limits::default() };
        let (code, out, _) = run_limited("df_disk", l10.clone(), vec![], Asks { disk: Some(30 << 30), ..Asks::default() }, &df, "echo ran");
        assert_eq!(code, Some(3), "{out}");
        assert!(out.contains("20.0 GB free") && out.contains("--disk 30.0 GB"), "{out}");
        let (code, out, _) = run_limited("df_ok", l10, vec![], Asks::default(), &df, "echo ran");
        assert!(code == Some(0) && out.contains("ran"), "{out}");
        let (code, out, _) = run_limited("df_bad", l, vec![], Asks::default(), &[("df", "exit 1")], "echo ran");
        assert!(code == Some(3) && out.contains("cannot read the free space") && !out.contains("ran\n"), "{out}");
    }

    /// The fake `nvidia-smi` (two GPUs with the given free MiB, the given `uuid, pid` lines) and `ps`: pid 111 is this user's,
    /// pid 222 is user alice's, any other pid is gone.
    #[cfg(target_os = "linux")]
    fn pick(name: &str, free: [u32; 2], apps: &str, need: u64) -> (Option<i32>, String) {
        let f = fx(name);
        let smi = format!(
            "case \"$1\" in --query-gpu=*) printf '1, GPU-b, {}\\n0, GPU-a, {}\\n';; *) printf '{apps}';; esac",
            free[1], free[0]
        );
        let ps = "me=$(id -u); case \"$2 $4\" in 'uid= 111') echo \" $me\";; 'user= 111') echo me;; 'uid= 222') echo ' 4242';; 'user= 222') echo alice;; *) exit 1;; esac";
        let bin = fake_bin(&f.dir, &[("nvidia-smi", &smi), ("ps", ps)]);
        let o = Command::new("sh")
            .arg("-c")
            .arg(format!("{GPU_PICK}\njob_gpu_pick {need}; c=$?; echo \"visible=$CUDA_VISIBLE_DEVICES\"; exit $c"))
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()))
            .env_remove("CUDA_VISIBLE_DEVICES")
            .output()
            .unwrap();
        assert!(o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_gpu_pick_takes_the_lowest_free_gpu_and_names_why_none_is() {
        assert_eq!(pick("pick_free", [9000, 9000], "", 8192), (Some(0), "GPU picked: 0 (free 9000 MiB)\nvisible=0\n".into()));
        let (c, out) = pick("pick_other", [9000, 9000], "GPU-b, 222\\n", 8192);
        assert!(c == Some(0) && out.contains("visible=0"), "{out}");
        let (c, out) = pick("pick_other0", [9000, 9000], "GPU-a, 222\\n", 8192);
        assert!(c == Some(0) && out.contains("GPU picked: 1 ") && out.contains("visible=1"), "{out}");
        let (c, out) = pick("pick_own", [9000, 9000], "GPU-a, 111\\n", 8192);
        assert!(c == Some(0) && out.contains("visible=0"), "my own process does not block: {out}");
        let (c, out) = pick("pick_mem", [500, 9000], "", 8192);
        assert!(c == Some(0) && out.contains("visible=1"), "{out}");
        let (c, out) = pick("pick_smallneed", [500, 9000], "", 400);
        assert!(c == Some(0) && out.contains("visible=0"), "{out}");
        let (c, out) = pick("pick_none", [9000, 500], "GPU-a, 222\\n", 8192);
        assert_eq!(c, Some(3), "{out}");
        assert!(out.contains("GPU 0: other user's pid 222 (alice)") && out.contains("GPU 1: only 500 MiB free") && out.ends_with("visible=\n"), "{out}");
        let (c, out) = pick("pick_gone", [9000, 9000], "GPU-a, 333\\nGPU-b, 222\\n", 8192);
        assert!(c == Some(3) && out.contains("pid 333 (owner unknown)"), "an owner that cannot be read is not taken as this user: {out}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_refused_gpu_pick_ends_the_run_with_its_reason_as_the_last_line_and_a_picked_one_reaches_the_command() {
        let smi = |free: u32| format!("case \"$1\" in --query-gpu=*) echo '0, GPU-a, {free}';; esac");
        let l = Limits { gpu_pick: Some(Mib(8192)), ..Limits::default() };
        let asks = || Asks { pick: Some(Mib(8192)), ..Asks::default() };
        let (code, out, _) = run_limited("pick_run", l.clone(), vec![], asks(), &[("nvidia-smi", &smi(9000))], "echo \"cuda=$CUDA_VISIBLE_DEVICES\"");
        assert!(code == Some(0) && out.contains("GPU picked: 0 (free 9000 MiB)\ncuda=0"), "{out}");
        let (code, out, _) = run_limited("pick_full", l, vec![], asks(), &[("nvidia-smi", &smi(100))], "echo ran");
        assert_eq!(code, Some(3), "{out}");
        let why = crate::run::reason::failure_reason(&out, 160, "12.0 GB").0;
        assert!(why.contains("no free GPU") && why.contains("GPU 0: only 100 MiB free"), "{why}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_stopped_run_removes_its_scratch_folder() {
        let (f, m, remote, run) = detached_fx("on_scratch_stop");
        let m = Machine { limits: Limits { local_scratch: true, ..Limits::default() }, ..m };
        let id = format!("1225-{}-stop", std::process::id());
        let dir = PathBuf::from(format!("/tmp/{}-job-{id}", sh(Path::new("/"), "id", &["-un"])));
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &["sleep 30".into()], 5, &Asks::default());
        let _ = run(&format!("export -f ssh; setsid bash -c {} & p=$!; sleep 1; kill -KILL -- -$p; wait", sq(&cmd)), &id);
        assert!(dir.is_dir(), "{} while the run goes", dir.display());
        assert_eq!(stop_remote(&f.ssh(), &m, "proj", &id).unwrap(), "the run on the machine was stopped");
        for _ in 0..50 {
            if !dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!dir.exists(), "the stop removes {}", dir.display());
        assert!(remote.join("w/proj/.job").join(&id).join("log").exists());
    }

    fn q(id: &str, state: &str, queued: Option<f64>, share: bool, on: &str) -> JobRecord {
        JobRecord::from_value(serde_json::json!({"id": id, "on": on, "state": state, "queued_at": queued, "share": share})).unwrap()
    }

    #[test]
    fn queue_runs_after_the_running_job_in_order_of_joining() {
        let mut jobs = vec![q("r", "running", None, false, "node1"), q("b", "waiting", Some(20.0), false, "node1"), q("a", "waiting", Some(10.0), false, "node1")];
        assert!(!queue_state(&jobs, &jobs[1]).0);
        assert!(queue_state(&jobs, &jobs[2]).1.unwrap().contains("running r"));
        jobs[0] = q("r", "done", None, false, "node1");
        assert!(queue_state(&jobs, &jobs[2]).0, "a joined first");
        assert_eq!(queue_state(&jobs, &jobs[1]), (false, Some("waiting for node1: queued behind a".into())));
    }

    #[test]
    fn other_machines_do_not_block_and_a_shared_running_job_blocks_an_exclusive_one() {
        let mut jobs = vec![q("r", "running", None, false, "node2"), q("s", "running", None, true, "node1"), q("a", "waiting", Some(10.0), false, "node1")];
        assert!(!queue_state(&jobs, &jobs[2]).0);
        jobs[1] = q("s", "done", None, true, "node1");
        assert!(queue_state(&jobs, &jobs[2]).0, "a job on another machine never blocks");
    }

    #[test]
    fn a_share_job_does_not_hold_the_line() {
        let jobs = vec![q("r", "done", None, false, "node1"), q("sh", "waiting", Some(5.0), true, "node1"), q("a", "waiting", Some(10.0), false, "node1")];
        assert!(queue_state(&jobs, &jobs[2]).0);
    }

    fn fetch_fx(name: &str) -> (Fx, JobRecord, PathBuf) {
        let f = fx(name);
        let code = f.home.join("w/h_a");
        std::fs::create_dir_all(code.join("results/sub")).unwrap();
        std::fs::write(code.join("results/a1.json"), "1").unwrap();
        std::fs::write(code.join("results/a2.json"), "2").unwrap();
        std::fs::write(code.join("results/b.csv"), "x").unwrap();
        let out = f.dir.join("out");
        let rec = JobRecord::from_value(serde_json::json!({
            "id": "j1", "state": "running", "on": "node1", "cwd": f.dir.display().to_string(), "code_dir": code.display().to_string(),
            "fetch": ["a*.json", "b.csv"], "fetch_to": out.display().to_string()
        }))
        .unwrap();
        (f, rec, out)
    }

    #[test]
    fn fetch_only_after_success() {
        let (f, rec, out) = fetch_fx("on_fetch_state");
        for s in ["failed", "stopped", "lost"] {
            let mut log = Vec::new();
            let e = fetch_if_done(&f.ssh(), &["rsync"], (&f.cfg, &[]), &rec, s, Some("n".into()), &mut log);
            assert_eq!(e, Ended { state: s.into(), note: Some("n".into()), fetched: None });
            assert!(log.is_empty());
        }
        assert!(!out.exists(), "nothing was copied");
    }

    #[test]
    fn fetch_after_success_copies_each_glob_and_names_the_files() {
        let (f, rec, out) = fetch_fx("on_fetch_ok");
        // rsync reaches the stand-in ssh through -e, as it reaches the real one
        let mut log = Vec::new();
        let e = fetch_if_done(&f.ssh(), &["rsync"], (&f.cfg, &[]), &rec, "done", None, &mut log);
        assert_eq!(e.state, "done", "{:?}", e.note);
        let mut got = e.fetched.clone().unwrap();
        got.sort();
        assert_eq!(got, ["a1.json", "a2.json", "b.csv"]);
        assert_eq!(std::fs::read_to_string(out.join("a2.json")).unwrap(), "2");
        assert!(!out.join("sub").exists());
        let l = String::from_utf8(log).unwrap();
        assert!(l.starts_with("### fetched 3 file(s) into ") && l.contains("a1.json") && l.contains("b.csv"), "{l}");
    }

    #[test]
    fn a_failed_fetch_fails_the_job_with_the_cause() {
        let (f, mut rec, _) = fetch_fx("on_fetch_bad");
        let bin = f.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_rsync = bin.join("rsync.sh");
        std::fs::write(&fake_rsync, "echo 'rsync: link_stat failed: No such file' >&2\nexit 23\n").unwrap();
        rec.set("fetch", serde_json::json!(["a*.json"]));
        let e = fetch_if_done(&f.ssh(), &["bash", fake_rsync.to_str().unwrap()], (&f.cfg, &[]), &rec, "done", None, &mut Vec::new());
        assert_eq!(e.state, "failed");
        let note = e.note.unwrap();
        assert!(note.contains("fetch from node1 failed: fetch of \"a*.json\" from node1 failed (rsync exit 23)"), "{note}");
    }
}
