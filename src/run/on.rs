//! `job run --on MACHINE`: run the command on a cluster machine (Part A of plan/specs/machines_map_build.md; reference: the Python draft
//! `job.py` at commit 38ab811 in `~/opt/jobs-run-on`).
//!
//! The job stays a local job whose command is one ssh call, so records, logs, `--after` chains and the dashboard work as for any job.
//! What differs: no PC memory check and no PC GPU queue (a per-machine queue instead), and the code is a pushed commit unpacked on the
//! machine.
//!
//! Environments (25 Dec 2026: a tree with another `pixi.lock` reinstalled the shared one under a running job, which died): each
//! environment is a folder `<root>/env_<env>` of its own, `<env>` a hash of the commit's `pixi.toml`, `pixi.lock`, the machine's other
//! `env_files` and its `env_build`. The folder holds its own copies of those files, pixi installs it there once (every environment of
//! the lock), and it is then made read-only. The code folders of the commits that share it lie inside, `env_<env>/code/h_<commit>`,
//! without `pixi.toml` and `pixi.lock`, so a `pixi run` anywhere in the code finds the environment's manifest. Runs use
//! `pixi run --frozen --no-install` and export pixi's own `PIXI_FROZEN` and `PIXI_NO_INSTALL`, so a pixi call inside the job cannot
//! install either. No start writes to an environment another job runs from. Every network call goes through [`ssh_run`] (and the
//! `rsync` of [`fetch_results`]); the program name is a parameter, so tests
//! put a stand-in `ssh` in place and never reach a real machine.

use super::backend::Backend;
use super::externals::{externals_of, External, RepoFlag};
use super::control::reconcile;
use crate::core::record::{lane_of, Lane, JobRecord, JOB_FAULT_EXIT, SCORE_ENV, SETUP_BROKEN_ENV, SETUP_BROKEN_EXIT};
use crate::core::state::State;
use crate::core::{when, Error, Result};
use serde_json::Value;
use std::io::{Read, Write};
use crate::run::progcheck::Remote;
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
/// How soon the run's ssh calls give up on a link that says nothing, so a silent drop ends in ssh's 255 and the job reads
/// `link-lost`: a probe after `interval_s` seconds of silence, the link dead after `count` unanswered probes. The defaults bear
/// two minutes of silence (a VPN that renews its tunnel), and no more: an unnoticed drop delays the reattach by that long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshAlive {
    pub interval_s: u32,
    pub count: u32,
}

impl Default for SshAlive {
    fn default() -> Self {
        SshAlive { interval_s: 15, count: 8 }
    }
}

impl SshAlive {
    fn opts(self) -> [String; 4] {
        ["-o".into(), format!("ServerAliveInterval={}", self.interval_s), "-o".into(), format!("ServerAliveCountMax={}", self.count)]
    }
}

/// ssh's `ConnectTimeout` in [`SSH_OWN_OPTS`], in seconds.
pub const CONNECT_TIMEOUT_S: u64 = 8;
/// What an `--on` job holds on this PC (its ssh client): about 0.1 GB.
pub const ON_MEM: u64 = 100 << 20;
/// The files every environment is made from; a machine's `env_files` may name more (what its `env_build` builds from). A change in any
/// of them gets an environment of its own.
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
    /// The working root on the machine (shared-disk layout: `<root>/<project>`, `<root>/env_<env>`, `<root>/env_<env>/code/h_<commit>`).
    pub root: String,
    /// The machine's pixi binary.
    pub pixi: String,
    /// The commit's paths that make up the environment: each is copied into the environment's folder and is part of its name.
    pub env_files: Vec<String>,
    /// Shell text run once in a new environment's folder, inside the environment, after pixi installed it: what builds from the
    /// `env_files` other than `pixi.toml` and `pixi.lock`.
    pub env_build: Option<String>,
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
    /// The second pinned repos of [`prepare_code`]: built by the run when they are not yet; their folders are its `JOB_EXT_<NAME>`.
    pub externals: &'a [External],
    /// The environment folder of [`prepare_code`], installed by the run when it is not yet. None: none to install.
    pub env: Option<&'a str>,
    /// The commit the code folder holds: the command's `JOB_COMMIT`.
    pub commit: Option<&'a str>,
    /// Pick a GPU with at least this much free memory.
    pub pick: Option<Mib>,
    /// The job's `--disk`, in bytes.
    pub disk: Option<u64>,
    /// A `--score` run: the command gets `JOB_SCORE=1`.
    pub score: bool,
    pub alive: SshAlive,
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

/// The start of one install of a folder (`$E`, called `$WHAT` in its messages), run in a session of its own so that it ends as a
/// whole. It holds the lock folder `.installing`, whose `owner` file reads `HOST PID BEAT`; the beat goes up every 5 s while the
/// install lives, and a beat that finds the install's shell gone stops what is left of it.
const LOCK_HELD: &str = r####"L="$E/.installing"; me="$(hostname) $$"
mine() { case "$(cat "$L/owner" 2>/dev/null)" in "$me "*) return 0 ;; esac; return 1; }
no() { echo "job run --on: $WHAT: refused: $*"; exit 3; }
echo "$me 0" > "$L/owner" || no "cannot write to $L"
(
    n=0; miss=0
    while kill -0 $$ 2>/dev/null; do
        sleep "${JOB_ENV_BEAT:-5}"; n=$((n+1))
        if mine; then echo "$me $n" > "$L/owner.new" && mv "$L/owner.new" "$L/owner"; miss=0; else miss=$((miss+1)); fi
        [ "$miss" -lt 2 ] || { echo "job run --on: $WHAT: the install lock $L was taken from this install: stopping it"; break; }
    done
    kill -TERM -- -$$ 2>/dev/null
) &
hb=$!
trap 'kill "$hb" 2>/dev/null; if mine; then rm -rf "$L"; fi' EXIT
trap 'exit 143' TERM INT
[ ! -e "$E/.ready" ] || exit 0
"####;

/// The end of one install: with everything read-only, the lock folder is renamed to `.ready`.
const LOCK_DONE: &str = r####"# the lock folder itself becomes the ready mark, in one rename: ready is never written by an install that lost its lock
mine || no "the install lock of $E was taken by $(cat "$L/owner" 2>/dev/null)"
kill "$hb" 2>/dev/null
mv -T "$L" "$E/.ready" || no "cannot mark $E ready"
case "$(cat "$E/.ready/owner" 2>/dev/null)" in
    "$me "*) ;;
    *) mv -T "$E/.ready" "$L" 2>/dev/null; no "the install lock of $E was taken as this install ended" ;;
esac
chmod a-w "$E" || no "cannot make $E read-only"
echo "### $WHAT installed: $E"
"####;

/// The install of an environment folder, between [`LOCK_HELD`] and [`LOCK_DONE`]: `$1` the folder, `$2` pixi, `$3` the nice level,
/// `$4` the machine's `env_build` (may be empty), the rest what to make read-only at the end.
const ENV_INSTALL: &str = r####"if [ -e "$E/.pixi" ]; then
    echo "### removing what an install that did not finish left in $E/.pixi"
    find "$E/.pixi" -type d -exec chmod u+w {} + 2>/dev/null; rm -rf "$E/.pixi" || no "cannot remove the unfinished $E/.pixi"
fi
# pixi.lock alone decides what is installed (--frozen). Whether it is the lock of pixi.toml is not checked here: the machine's pixi
# may be older than the one that wrote the lock, and then calls a matching lock stale (seen on a real machine, 0.81 against 0.84)
echo "### installing every environment of pixi.lock into $E (nice $N)"
nice -n "$N" "$PIXI" install --frozen --all --manifest-path "$E/pixi.toml" || no "pixi install failed in $E (exit $?)"
[ -d "$E/.pixi/envs/default/conda-meta" ] || no "pixi install left no default environment in $E"
if [ -n "$BUILD" ]; then
    echo "### building in $E: $BUILD"
    (cd "$E" && nice -n "$N" "$PIXI" run --frozen --no-install --manifest-path "$E/pixi.toml" bash -c "$BUILD") || no "the machine's env_build failed in $E (exit $?): $BUILD"
fi
# read-only: the folders of the environment and the files that are its alone (pixi may link a file from its cache into several
# environments: such a file's mode is not this environment's to change), and the environment files with what was built from them
find "$E/.pixi" -type d -exec chmod a-w {} + || no "cannot make the folders of $E/.pixi read-only"
find "$E/.pixi" -type f -links 1 -exec chmod a-w {} + || no "cannot make the files of $E/.pixi read-only"
for f in "$@"; do [ ! -e "$f" ] || chmod -R a-w "$f" || no "cannot make $f read-only"; done
"####;

/// The build of an external's folder, between [`LOCK_HELD`] and [`LOCK_DONE`]: `$1` the folder, `$2` pixi, `$3` the nice level,
/// `$4` the build text, `$5` the environment folder it builds inside.
const EXT_BUILD: &str = r####"echo "### building $WHAT in $E: $BUILD"
(cd "$E" && PIXI_FROZEN=true PIXI_NO_INSTALL=true nice -n "$N" "$PIXI" run --frozen --no-install --manifest-path "$MAIN/pixi.toml" bash -c "$BUILD") || no "its build failed in $E (exit $?): $BUILD. It builds inside the job's environment and the machine's installs; an external that needs an environment of its own is not supported. The build's last lines are above"
find "$E" -mindepth 1 -path "$L" -prune -o \( -type d -o \( -type f -links 1 \) \) -exec chmod a-w {} + || no "cannot make $E read-only"
"####;

/// The script of one install: its arguments as `vars` names them, then the lock, `body` and the ready mark.
fn install_script(vars: &str, body: &str) -> String {
    format!("{vars}\n{LOCK_HELD}{body}{LOCK_DONE}")
}

/// The sh function `job_once FOLDER WHAT THIS SCRIPT...`: see that FOLDER is installed, running `bash -c SCRIPT...` when it is not
/// ([`install_script`]). One run installs while the others wait. A lock whose install is gone is taken over: at once when it is this
/// machine's and no process of its session is left, else (another machine on a shared disk) when its beat has stood still for 2
/// minutes. A folder that cannot be written to is refused with the system's own message.
const ONCE: &str = r####"job_once() {
    local E=$1 what=$2 this=$3 L="$1/.installing" seen= same=0 told= tries=0 e u now host pid gone S
    shift 3
    while [ ! -e "$E/.ready" ]; do
        if e=$(mkdir "$L" 2>&1); then
            if [ -e "$E/.ready" ]; then rmdir "$L"; break; fi
            (
                trap 'kill -TERM -- -"$u" 2>/dev/null; exit 143' TERM INT
                setsid bash -c "$@" &
                u=$!; wait "$u"
            ) || { echo "job run --on: $what: refused: the install of $E did not finish (exit $?; its own lines are above)"; return 3; }
            continue
        fi
        if [ ! -d "$L" ]; then
            tries=$((tries+1)); [ "$tries" -ge 3 ] || continue
            [ ! -e "$E/.ready" ] || break
            echo "job run --on: $what: refused: cannot write to $E: $e"; return 3
        fi
        tries=0
        now=$(cat "$L/owner" 2>/dev/null || true); host=${now%% *}; pid=${now#* }; pid=${pid%% *}
        gone=
        if [ -n "$pid" ] && [ "$host" = "$(hostname)" ] && ! kill -0 -- -"$pid" 2>/dev/null; then
            gone="no process of its install ($now) is left on this machine"
        elif [ "$now" = "$seen" ]; then
            # also on this machine: the process number may by now be another program's
            same=$((same+1)); [ "$same" -lt "${JOB_ENV_STALE:-24}" ] || gone="its install (${now:-no owner written}) has shown no sign of life for $((same*5)) s"
        else
            seen=$now; same=0
        fi
        if [ -n "$gone" ]; then
            echo "### taking over the install lock $L: $gone"
            S="$E/.stale.$(hostname).$$"
            if mv -T "$L" "$S" 2>/dev/null; then
                # a lock another run took over and holds alive in the meantime goes back to it
                if [ "$(cat "$S/owner" 2>/dev/null || true)" = "$now" ]; then rm -rf "$S"; else mv -T "$S" "$L" 2>/dev/null || rm -rf "$S"; fi
            fi
            seen=; same=0; continue
        fi
        [ -n "$told" ] || { echo "### waiting: another run is installing $this ($now)"; told=1; }
        sleep "${JOB_ENV_POLL:-5}"
    done
}
"####;

/// The sh function `job_env`: see that the environment folder is installed.
const ENV_READY: &str = r####"job_env() {
    E=__ENV__; L="$E/.installing"
    echo "### environment: $E"
    [ -f "$E/pixi.toml" ] && [ -f "$E/pixi.lock" ] || { echo "job run --on: environment: refused: $E lacks its pixi.toml or pixi.lock"; return 3; }
    # the run starts in this folder: a manifest here or above it would be what a plain `pixi run` of the job finds, not the job's own
    d=$PWD
    while [ -n "$d" ]; do
        if [ -e "$d/pixi.toml" ] || grep -qs '^\[tool\.pixi' "$d/pyproject.toml"; then echo "job run --on: environment: refused: $d holds a pixi manifest, which a pixi call from the run's folder $PWD would use instead of the job's own: move it away"; return 3; fi
        d=${d%/*}
    done
    job_once "$E" environment "this environment" __INSTALL__ job-env "$E" __PIXI__ __NICE__ __BUILD__ "$E/pixi.toml" "$E/pixi.lock" __FILES__ || return 3
    [ -d "$E/.pixi/envs/default/conda-meta" ] || { echo "job run --on: environment: refused: $E is marked ready but holds no default environment"; return 3; }
    echo "### environment ready: $E"
}
"####;

/// The sh function `job_externals`: see that each external's folder is built, inside the environment folder `env`.
fn externals_ready(m: &Machine, env: &str, externals: &[External], nice: u32) -> String {
    let script = sq(&install_script("E=$1; PIXI=$2; N=$3; BUILD=$4; MAIN=$5; WHAT=\"external $6\"; shift 6", EXT_BUILD));
    let each: String = externals
        .iter()
        .map(|x| {
            let name = x.name.as_str();
            let folder = remote_path(&format!("{}/{}", m.root, x.folder_under_root()));
            format!(
                "    [ -f {folder}/.job_commit ] || {{ echo \"job run --on: external {name}: refused: \"{folder}\" is not there (removed since the job was made)\"; return 3; }}\n    \
                 job_once {folder} \"external {name}\" \"external {name}\" {script} job-ext {folder} {pixi} {nice} {build} {env} {name} || return 3\n",
                pixi = remote_path(&m.pixi),
                build = sq(x.build.as_str()),
                env = remote_path(env),
            )
        })
        .collect();
    format!("job_externals() {{\n{each}}}\n")
}

/// A check the detached runner makes before the command, and the exit code the job ends with when it fails.
struct Check {
    call: String,
    fails_with: i64,
}

/// What the detached runner does for the machine's limits before the command: `(setup lines, checks that must pass, in order)`.
fn limit_lines(m: &Machine, asks: &Asks, overridden: &[(String, &str)], nice: u32) -> (String, Vec<Check>) {
    let (mut setup, mut checks) = (String::new(), Vec::new());
    let fault = |call: String| Check { call, fails_with: JOB_FAULT_EXIT };
    if m.limits.local_scratch {
        // made new (a folder someone else put there is refused) and removed however the run ends, a stop included
        setup += &format!(
            "S=\"/tmp/$(id -un)-job-${{1##*/}}\"\nif ! mkdir -m 700 \"$S\"; then echo \"job run --on: local_scratch: refused: cannot make $S\"; echo 125 > \"$1/exit\"; exit 125; fi\ntrap 'rm -rf \"$S\"' EXIT; trap 'exit 143' TERM INT\nexport {}\n",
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
        checks.push(fault("job_disk_check".to_string()));
    }
    if let Some(env) = asks.env {
        let files: Vec<String> = by_hand(m).iter().map(|f| format!("\"$E/{f}\"")).collect();
        setup += ONCE;
        setup += &ENV_READY
            .replace("__ENV__", &remote_path(env))
            .replace("__INSTALL__", &sq(&install_script("E=$1; PIXI=$2; N=$3; BUILD=$4; WHAT=environment; shift 4", ENV_INSTALL)))
            .replace("__PIXI__", &remote_path(&m.pixi))
            .replace("__NICE__", &nice.to_string())
            // fallback: no `env_build` is the empty text, which the install reads as nothing to build
            .replace("__BUILD__", &sq(m.env_build.as_deref().unwrap_or("")))
            .replace("__FILES__", &files.join(" "));
        checks.push(fault("job_env".to_string()));
        if !asks.externals.is_empty() {
            setup += &externals_ready(m, env, asks.externals, nice);
            checks.push(Check { call: "job_externals".to_string(), fails_with: SETUP_BROKEN_EXIT });
        }
    }
    if let Some(Mib(need)) = asks.pick {
        setup += GPU_PICK;
        setup.push('\n');
        checks.push(fault(format!("job_gpu_pick {need}")));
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
        let env_build = match t.and_then(|t| t.get("env_build")) {
            None => None,
            Some(toml::Value::String(b)) if !b.trim().is_empty() => Some(b.clone()),
            Some(_) => return err(format!("job run --on: {}: machine {name:?}: `env_build` must be shell text (a string that is not empty)", file.display())),
        };
        for f in &env_files {
            if !plain_path(f) {
                return err(format!("job run --on: {}: machine {name:?}: `env_files` entry {f:?} must be a plain path inside the repo (letters, digits, . _ - /)", file.display()));
            }
        }
        out.push(Machine { name: name.clone(), ssh: ssh.to_string(), root: root.to_string(), pixi: pixi.to_string(), env_files, env_build, env, limits });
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

pub(super) fn git_raw(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git").arg("-C").arg(cwd).args(args).output().map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))
}

pub(super) fn git_out(cwd: &Path, args: &[&str]) -> Result<String> {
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

/// Step 1 on the machine: where the commit's code folder and its environment folder are, and whether they are there; if not, the code
/// folders of any layout there, newest first, each with its commit: `base` for one that has its own file list (`.job_files`),
/// `bare` for one without. `unlisted 1`: the code folder is there but has no such list. A list is a folder's own when its first line
/// names that folder: a `job` from before the lists copies its base's list into a folder of another commit.
const PROBE: &str = r#"set -e
R=__ROOT__; E="$R/env___KEY__"; D="$E/code/h___SHORT__"
echo "threads $(nproc)"; echo "code $D"; echo "env $E"
__CHECK__
__EXTERNALS__
if [ -d "$D" ]; then echo "exists 1"; [ -f "$D/.job_files" ] && [ "$(head -n 1 "$D/.job_files")" = "$D" ] || echo "unlisted 1"; __STATE__; exit 0; fi
for b in $(ls -dt "$R"/h_*/ "$R"/env_*/code/h_*/ 2>/dev/null | head -40); do
    b=${b%/}
    if [ -f "$b/.job_commit" ]; then c=$(head -c 64 "$b/.job_commit" | tr -cd 0-9a-f); else c=$(basename "$b" | sed 's/^h_//; s/-.*//' | tr -cd 0-9a-f); fi
    k=bare; [ -f "$b/.job_files" ] && [ "$(head -n 1 "$b/.job_files")" = "$b" ] && k=base
    echo "$k $b $c"
done
"#;

/// The answer line on how the environment folder `$E` stands.
const ENV_STATE: &str = r#"if [ -e "$E/.ready" ]; then echo "state ready"; else echo "state new"; fi"#;

/// The probe's lines that look for the command's program; a refusal names the program and the machine. A full path is checked
/// as it is. A bare name is checked only in an installed environment (`$E/.ready`), looked up as the run finds it: in that
/// environment, beside the machine's pixi, then on the machine's PATH. A new environment cannot be checked: the run itself
/// installs it from `pixi.lock`, so before that nothing on the machine says which programs it will hold, and a program that
/// only the environment brings would be refused wrongly. A manifest with its own activation tells nothing either. A pixi task
/// is no exception here: `check_words` refuses one before, and one word is shell text, which never runs a task.
fn program_check(m: &Machine, program: Option<&Remote>) -> String {
    match program {
        None => String::new(),
        Some(Remote::Path(p)) => format!(
            "[ -f {q} ] && [ -x {q} ] || {{ echo {why} >&2; exit 4; }}",
            q = sq(p),
            why = sq(&format!("{p}: not found or not executable on machine {}", m.name))
        ),
        Some(Remote::Name { name, env }) => {
            let vars: String = m.env.iter().map(|(k, v)| format!("export {}; ", machine_var(k, v))).collect();
            // the name and the environment hold only letters, digits and `_.+-` (`remote_program`)
            format!(
                "B=\"$E/.pixi/envs/{env}/bin\"\n\
                 if [ -e \"$E/.ready\" ] && ! grep -qs activation \"$E/pixi.toml\"; then\n\
                 ( {vars}export PATH=\"$B:$(dirname {pixi}):$PATH\"; command -v -- {name} >/dev/null ) || {{ P=$( {vars}printf %s \"$B:$(dirname {pixi}):$PATH\" | cut -d: -f1-3 ); \
                 echo \"{name} not found on the job's PATH on machine \"{machine}\" (PATH=$P, first 3 entries)\" >&2; exit 4; }}\n\
                 fi",
                pixi = remote_path(&m.pixi),
                machine = sq(&m.name)
            )
        }
    }
}

/// `NAME="value"` for the machine's shell: `$NAME` in the value expands there; `"`, `\\` and backquote are escaped.
fn machine_var(k: &str, v: &str) -> String {
    format!("{k}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"").replace('`', "\\`"))
}

/// Step 2 on the machine (the commit's archive on stdin): make the environment folder unless it is there (the commit's environment
/// files and an empty `code/`), then the code folder in it: the base folder (see [`choose_base`], if any) without
/// `results/`, `.pixi` and the environment files, then without every file its own commit held and this one does not (so only what was
/// untracked there is carried), the commit unpacked over it, `pixi.toml` and `pixi.lock` taken out (the environment folder's are the
/// ones pixi reads), and the folder's path and the commit's file list written as `.job_files`. Each is made beside its place and renamed into it, so no half-made folder is ever seen, and nothing already there is
/// written to.
const COPY: &str = r#"set -e
R=__ROOT__; E=__ENV__; D=__CODE__; base=__BASE__
[ -d "$R" ] || { echo "no folder $R on the machine: make it (the machine's root)" >&2; exit 3; }
me="$(hostname).$$"; U="$R/.new_env.$me"; A="$R/.new_tar.$me"; T="$E/code/.new_code.$me"; L="$R/.new_list.$me"; G="$R/.new_gone.$me"
trap 'rm -rf "${U:?}" "${A:?}" "${T:?}" "${L:?}" "${G:?}"' EXIT
cat > "$A"
if [ ! -d "$E" ]; then
    mkdir -p "$U/code"
    tar -x -C "$U" -f "$A" __FILES__
    chmod a-w "$U/pixi.toml" "$U/pixi.lock"
    for f in __SCRIPTS__; do chmod a-w "$U/$f"; done
    mv -T "$U" "$E" 2>/dev/null || [ -d "$E" ] || { echo "cannot make the environment folder $E" >&2; exit 3; }
fi
if [ ! -d "$D" ]; then
    mkdir "$T"
    # the files the archive holds (folders end in /), one per line, in byte order as `comm` needs
    tar -t --quoting-style=literal -f "$A" > "$G"
    sed '/\/$/d' "$G" > "$L"
    LC_ALL=C sort -o "$L" "$L"
    if [ -n "$base" ]; then
        rsync -a --exclude=/results/ --exclude=/.pixi __EXCLUDES__ "$base"/ "$T"/
        sed 1d "$base/.job_files" > "$T/.job_files"
        LC_ALL=C comm -23 "$T/.job_files" "$L" > "$G"
        top=$(cd "$T" && pwd -P)
        while IFS= read -r f; do
            case $f in
                */*)
                    # no folder: the file is not there either
                    [ -d "$T/${f%/*}" ] || continue
                    # a job may have put a link where the folder was: removing through it would delete a file elsewhere
                    at=$(cd "$T/${f%/*}" && pwd -P)
                    case "$at/" in "$top"/*) ;; *) echo "cannot make the code folder $D: $f of $base is to be removed but lies behind a link out of the code folder ($at)" >&2; exit 3;; esac;;
            esac
            rm -f -- "${T:?}/${f:?}"
            # the folders this leaves empty
            d=$f
            while case $d in */*) true;; *) false;; esac; do
                d=${d%/*}
                [ -d "$T/$d" ] && [ ! -h "$T/$d" ] && [ -z "$(ls -A "$T/$d")" ] || break
                rmdir "${T:?}/${d:?}"
            done
        done < "$G"
        echo "base $base"
    fi
    tar -x -C "$T" -f "$A"
    rm -f "$T/pixi.toml" "$T/pixi.lock"
    echo __COMMIT__ > "$T/.job_commit"
    { echo "$D"; cat "$L"; } > "$T/.job_files"
    mv -T "$T" "$D" 2>/dev/null || [ -d "$D" ] || { echo "cannot make the code folder $D" >&2; exit 3; }
fi
__STATE__
"#;

/// Step 2 for one external (its commit's archive on stdin): unpack it beside its place, without `pixi.toml` and `pixi.lock` (a
/// pixi call from there would take them for the job's), with `.job_commit`, and rename it into place.
const EXT_COPY: &str = r#"set -e
R=__ROOT__; D="$R/__FOLDER__"
[ -d "$R" ] || { echo "no folder $R on the machine: make it (the machine's root)" >&2; exit 3; }
mkdir -p "${D%/*}"
T="${D%/*}/.new.$(hostname).$$"
trap 'rm -rf "${T:?}"' EXIT
mkdir "$T"
tar -x -C "$T" || { echo "cannot unpack external __NAME__ into $T" >&2; exit 3; }
for f in .ready .installing; do [ ! -e "$T/$f" ] || { echo "external __NAME__ holds a file $f, which marks how far its build is: rename it" >&2; exit 3; }; done
rm -f "$T/pixi.toml" "$T/pixi.lock"
echo __COMMIT__ > "$T/.job_commit"
mv -T "$T" "$D" 2>/dev/null || [ -d "$D" ] || { echo "cannot make the folder $D of external __NAME__" >&2; exit 3; }
"#;

/// Ship each external the machine does not hold yet (`got`: the probe's answer).
fn place_externals(ssh: &[&str], m: &Machine, externals: &[External], got: &std::collections::HashMap<String, String>) -> Result<()> {
    for x in externals {
        let name = x.name.as_str();
        if got.contains_key(&format!("has_{name}")) {
            continue;
        }
        let tar = git_raw(&x.repo, &["archive", x.commit.as_str()])?;
        if !tar.status.success() {
            return err(format!("job run --on: git archive of external {name:?} failed: {}", String::from_utf8_lossy(&tar.stderr).trim()));
        }
        let copy = EXT_COPY.replace("__ROOT__", &remote_path(&m.root)).replace("__FOLDER__", &x.folder_under_root()).replace("__COMMIT__", x.commit.as_str()).replace("__NAME__", name);
        answer(&ssh_run(ssh, m, &copy, tar.stdout, SSH_TIMEOUT)?, m)?;
    }
    Ok(())
}

/// The machine's `env_files` other than `pixi.toml` and `pixi.lock`: what its `env_build` builds from.
fn by_hand(m: &Machine) -> Vec<&str> {
    m.env_files.iter().map(String::as_str).filter(|f| !ENV_FILES.contains(f)).collect()
}

/// The git object of `path` in `commit`; None: the commit does not hold it.
pub(super) fn object_id(cwd: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    let r = git_raw(cwd, &["rev-parse", "--verify", "-q", &format!("{commit}:{path}")])?;
    match r.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&r.stdout).trim().to_string())),
        Some(1) => Ok(None),
        c => err(format!("job run --on: git rev-parse {commit}:{path} failed (exit {})", code_text(c))),
    }
}

/// The text of the file `path` in `commit`.
fn file_text(cwd: &Path, commit: &str, path: &str) -> Result<String> {
    git_out(cwd, &["show", &format!("{commit}:{path}")])
}

/// The first package `pixi.lock` installs from a path instead of an address (an editable package, a local build). One environment
/// serves every commit with the same lock, so such a package would be the first commit's code for all of them.
fn path_package(lock: &str) -> Option<String> {
    lock.lines().find_map(|l| {
        let l = l.trim_start();
        let at = l.strip_prefix("- pypi: ").or_else(|| l.strip_prefix("- conda: "))?.trim();
        (!at.contains("://")).then(|| at.to_string())
    })
}

/// Every table named `name` in a manifest, at any depth (`[tasks]`, `[feature.X.tasks]`, `[target.linux-64.tasks]` ...).
fn tables<'a>(v: &'a toml::Table, name: &str, out: &mut Vec<&'a toml::Table>) {
    for (k, x) in v {
        if let Some(t) = x.as_table() {
            if k == name {
                out.push(t);
            }
            tables(t, name, out);
        }
    }
}

fn manifest(text: &str) -> Result<toml::Table> {
    text.parse().map_err(|e| Error::Other(format!("job run --on: the commit's pixi.toml is not valid TOML: {e}")))
}

/// The task names of a `pixi.toml`.
fn task_names(manifest: &toml::Table) -> Vec<String> {
    let mut found = Vec::new();
    tables(manifest, "tasks", &mut found);
    found.iter().flat_map(|t| t.keys().cloned()).collect()
}

/// Whether `value` names the job's code folder, as `$JOB_CODE` or `${JOB_CODE}`.
fn names_code(value: &str) -> bool {
    value.contains("${JOB_CODE}") || value.match_indices("$JOB_CODE").any(|(i, m)| !value[i + m.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

/// Whether the shell text `text` assigns `k` a value the shell fills in from the code folder: `k=...$JOB_CODE...`, outside single quotes.
fn shell_sets(text: &str, k: &str) -> bool {
    let start = format!("{k}=");
    let separator = |c: char| c.is_whitespace() || ";&|()<>".contains(c);
    text.match_indices(&start).any(|(i, _)| {
        if text[..i].chars().next_back().is_some_and(|c| !separator(c)) {
            return false;
        }
        // the assignment's value up to its first unquoted separator, without what single quotes keep as written
        let (mut value, mut single, mut double) = (String::new(), false, false);
        for c in text[i + start.len()..].chars() {
            match c {
                '\'' if !double => single = !single,
                '"' if !single => double = !double,
                c if !single && !double && separator(c) => break,
                c if !single => value.push(c),
                _ => {}
            }
        }
        names_code(&value)
    })
}

/// Whether the command `words` itself sets `k` from the code folder: a word `k=...$JOB_CODE...`, or such an assignment in shell
/// text (the text of a `sh -c` or `bash -c`, or a command of one word).
fn sets_from_code(words: &[String], k: &str) -> bool {
    if let [text] = words {
        return shell_sets(text, k);
    }
    let shell_text = |i: usize| {
        i >= 2
            && words[i - 1].starts_with('-')
            && words[i - 1].ends_with('c')
            && words[..i - 1].iter().rev().find(|w| !w.starts_with('-')).is_some_and(|w| matches!(w.rsplit('/').next(), Some("sh" | "bash")))
    };
    let word_sets = |w: &str| w.strip_prefix(k).and_then(|r| r.strip_prefix('=')).is_some_and(names_code);
    words.iter().enumerate().any(|(i, w)| if shell_text(i) { shell_sets(w, k) } else { word_sets(w) })
}

/// What to put in the command so that it sets each of `vars` (name, the manifest's value) from the code folder.
fn words_to_set(vars: &[(&str, &str)], words: &[String]) -> String {
    let values: Vec<(&str, String)> = vars
        .iter()
        .map(|&(k, v)| {
            let mut new = v.to_string();
            for root in ["PIXI_PROJECT_ROOT", "PIXI_WORKSPACE_ROOT"] {
                new = new.replace(&format!("${{{root}}}"), "$JOB_CODE").replace(&format!("${root}"), "$JOB_CODE");
            }
            // fallback: a value that names no folder variable (the manifest's path, the project's name) gives no words to copy
            if new == v {
                new = "$JOB_CODE/...".to_string();
            }
            (k, new)
        })
        .collect();
    let exports: String = values.iter().map(|(k, v)| format!("export {k}=\"{v}\"; ")).collect();
    if words.len() == 1 {
        return format!("put `{}` before the program in the shell text", exports.trim_end());
    }
    // a word of its own expands `$JOB_CODE` and `$HOME` on the machine and keeps every other `$` as written
    let only_code_and_home = |v: &str| {
        let mut rest = v.to_string();
        for n in ["JOB_CODE", "HOME"] {
            rest = rest.replace(&format!("${{{n}}}"), "").replace(&format!("${n}"), "");
        }
        !rest.contains('$')
    };
    if values.iter().all(|(_, v)| only_code_and_home(v)) {
        let env: Vec<String> = values.iter().map(|(k, v)| sq(&format!("{k}={v}"))).collect();
        format!("put `env {}` just before the program (after `-e NAME` if the command has one, so the environment's activation does not set it again)", env.join(" "))
    } else {
        format!("put `bash -c {}` in place of the program and its arguments (PROGRAM ARGS)", sq(&format!("{exports}PROGRAM ARGS")))
    }
}

/// A path inside a repo that the machine's shell lines can hold as written.
fn plain_path(f: &str) -> bool {
    !f.is_empty() && !f.starts_with('/') && !f.starts_with('-') && f.split('/').all(|p| !p.is_empty() && p != "." && p != "..") && f.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
}

/// A regular file of a commit: its git object and text.
type Blob = (String, String);
/// The commit's regular file at a path; None: it holds none there.
type CommitFile<'a> = dyn Fn(&str) -> Result<Option<Blob>> + 'a;

/// What a manifest's `[activation]` tables need on the machine.
#[derive(Debug, Default, PartialEq, Eq)]
struct Activation {
    /// The variables the command sets from the code folder in place of the manifest's value.
    from_code: Vec<String>,
    /// The activation scripts the environment's folder needs beside the manifest: path and git object. Scripts under `env_files`
    /// are copied there already.
    scripts: Vec<(String, String)>,
}

/// Why the activation script `text` cannot run from the environment's folder, without the rest of the project beside it: it reads
/// another file, or sets a variable from the project's folder. Not found: a path that goes there through another program's output.
fn needs_the_project(text: &str) -> Option<String> {
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        for part in line.split([';', '&', '|', '(', ')', '{', '}']) {
            let mut words = part.split_whitespace().skip_while(|w| matches!(*w, "then" | "do" | "else" | "!"));
            if matches!(words.next(), Some("source" | ".")) {
                return Some(format!("reads another file ({line:?})"));
            }
        }
        for (at, _) in line.match_indices('=') {
            let head = &line[..at];
            let head = head.trim_end_matches('+');
            let name = head.rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().filter(|n| !n.is_empty());
            let Some(name) = name else { continue };
            let starts_a_word = head[..head.len() - name.len()].chars().next_back().is_none_or(|c| c.is_whitespace() || ";&|(".contains(c));
            let value = &line[at + 1..];
            if starts_a_word && ["PIXI_PROJECT_", "PIXI_WORKSPACE_", "BASH_SOURCE"].iter().any(|m| value.contains(m)) {
                return Some(format!("sets {name} from the project's folder, which on the machine is the environment's folder"));
            }
        }
    }
    None
}

/// The git object of the activation script `path` that goes to the environment's folder; the reason why it cannot go there.
/// `file` gives a commit's regular file at a path as (git object, text).
fn script_to_bring(path: &str, file: &CommitFile<'_>) -> std::result::Result<String, String> {
    if path.starts_with('/') || path.starts_with('~') || path.starts_with('$') || path.split('/').any(|c| c == "..") {
        return Err("it lies outside the project".into());
    }
    if !plain_path(path) {
        return Err("its path has other characters than letters, digits, . _ - /".into());
    }
    let Some((object, text)) = file(path).map_err(|e| e.to_string())? else {
        return Err("the commit holds no such file (commit it, or name it in the machine's `env_files`)".into());
    };
    match needs_the_project(&text) {
        Some(why) => Err(format!("it {why} (to copy what it needs, name that in the machine's `env_files`)")),
        None => Ok(object),
    }
}

/// What in a manifest's `[activation]` tables cannot work on the machine, where the manifest lies in the environment's folder and
/// not in the code: a script that cannot go to that folder ([`script_to_bring`]), a variable set from the manifest's folder that the
/// command `words` does not set from the code folder itself.
fn activation_fault(manifest: &toml::Table, env_files: &[String], words: &[String], file: &CommitFile<'_>) -> std::result::Result<Activation, String> {
    let mut found = Vec::new();
    tables(manifest, "activation", &mut found);
    let mut scripts: Vec<(String, String)> = Vec::new();
    let (mut set, mut unset): (Vec<String>, Vec<(&str, &str)>) = (Vec::new(), Vec::new());
    for t in found {
        // fallback: an activation table without a list of scripts has none to check
        for s in t.get("scripts").and_then(toml::Value::as_array).into_iter().flatten().filter_map(toml::Value::as_str) {
            let s = s.trim_start_matches("./");
            if !env_files.iter().any(|f| s == f || s.starts_with(&format!("{f}/"))) && !scripts.iter().any(|(p, _)| p == s) {
                let object = script_to_bring(s, file).map_err(|why| format!("its activation script {s:?} would be missing there: {why}"))?;
                scripts.push((s.to_string(), object));
            }
        }
        // fallback: an activation table without variables has none to check
        for (k, v) in t.get("env").and_then(toml::Value::as_table).into_iter().flatten() {
            let Some(v) = v.as_str().filter(|v| v.contains("PIXI_PROJECT_") || v.contains("PIXI_WORKSPACE_")) else { continue };
            if sets_from_code(words, k) {
                if !set.contains(k) {
                    set.push(k.clone());
                }
            } else if !unset.iter().any(|(n, _)| *n == k.as_str()) {
                unset.push((k, v));
            }
        }
    }
    if unset.is_empty() {
        return Ok(Activation { from_code: set, scripts });
    }
    let named: Vec<String> = unset.iter().map(|(k, v)| format!("its activation variable {k} = {v:?}")).collect();
    Err(format!(
        "{} set from the manifest's folder, which is not the code there. Set {} from $JOB_CODE in the command: {}",
        if named.len() == 1 { format!("{} is", named[0]) } else { format!("{} are", named.join(" and ")) },
        if named.len() == 1 { "it" } else { "them" },
        words_to_set(&unset, words)
    ))
}

/// The environment of `commit` on machine `m`: its name's hash and the environment files the commit holds.
struct EnvOf {
    key: String,
    files: Vec<String>,
    /// The activation scripts that go there too.
    scripts: Vec<String>,
    /// The variables the command sets from the code folder in place of the manifest's value.
    from_code: Vec<String>,
}

/// What names the environment of `commit`: a hash of its `pixi.toml`, `pixi.lock`, the machine's other `env_files` there and the
/// machine's `env_build`. Refused, naming the cause: a commit without `pixi.toml` or `pixi.lock`, a lock that installs a package from
/// a path, and a commit that holds an `env_files` path to build from on a machine without `env_build`.
fn env_of(m: &Machine, cwd: &Path, commit: &str, words: &[String]) -> Result<EnvOf> {
    let short = &commit[..7];
    let mut all = String::from("layout 2\n");
    let mut files = Vec::new();
    for f in ENV_FILES.iter().copied().chain(by_hand(m)) {
        let id = object_id(cwd, commit, f)?;
        if id.is_none() && ENV_FILES.contains(&f) {
            return err(format!("job run --on: commit {short} has no {f}: commit it, the machine's environment is made from it"));
        }
        if id.is_some() {
            files.push(f.to_string());
        }
        // fallback: a path of `env_files` the commit does not hold is part of the name as "absent"
        all += &format!("{f} {}\n", id.unwrap_or_else(|| "absent".to_string()));
    }
    let regular = |path: &str| -> Result<Option<Blob>> {
        let listed = git_out(cwd, &["ls-tree", commit, "--", path])?;
        // a link or a folder is not a file of the commit that can be copied alone
        match listed.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["100644" | "100755", "blob", object, ..] => Ok(Some((object.to_string(), file_text(cwd, commit, path)?))),
            _ => Ok(None),
        }
    };
    let Activation { from_code, scripts } = activation_fault(&manifest(&file_text(cwd, commit, "pixi.toml")?)?, &m.env_files, words, &regular)
        .map_err(|why| Error::Other(format!("job run --on: commit {short}: pixi.toml lies in the environment's folder on the machine, not in the code, and {why}")))?;
    // a second manifest in the commit: a pixi call from its folder would find it, and with installs off run without its environment
    for f in git_out(cwd, &["ls-tree", "-r", "--name-only", commit])?.lines() {
        let second = match f.rsplit('/').next() {
            Some("pixi.toml") => f != "pixi.toml",
            Some("pyproject.toml") => file_text(cwd, commit, f)?.lines().any(|l| l.starts_with("[tool.pixi")),
            _ => false,
        };
        if second {
            return err(format!("job run --on: commit {short} holds a second pixi manifest, {f}: a pixi call from its folder on the machine would use it instead of the job's environment, with nothing installed for it. Remove it from the commit"));
        }
    }
    if let Some(at) = path_package(&file_text(cwd, commit, "pixi.lock")?) {
        return err(format!(
            "job run --on: commit {short}: pixi.lock installs a package from the path {at:?}. An environment on the machine serves every commit with the same lock, so that package would stay the first commit's code: not supported; build it with the machine's `env_build` or import the code from $JOB_CODE"
        ));
    }
    let built: Vec<&str> = files.iter().map(String::as_str).filter(|f| !ENV_FILES.contains(f)).collect();
    match &m.env_build {
        Some(b) => all += &format!("env_build {b}\n"),
        None if !built.is_empty() => {
            return err(format!(
                "job run --on: machine {}: commit {short} holds {} (in the machine's `env_files`), which is built by hand, and a new environment would lack it: give the machine `env_build` (shell text run once in the new environment's folder, for example the build command) in the machine list",
                m.name,
                built.join(", ")
            ))
        }
        None => {}
    }
    // after the check above: a script is copied, not built from
    for (path, object) in &scripts {
        all += &format!("activation {path} {object}\n");
    }
    let key = git_hash(cwd, &all)?;
    let scripts = scripts.into_iter().map(|(path, _)| path).collect();
    Ok(EnvOf { key, files, scripts, from_code })
}

/// The first 12 characters of git's hash of `text`: the name of a folder made from what `text` says.
pub(super) fn git_hash(cwd: &Path, text: &str) -> Result<String> {
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))?;
    child.stdin.take().expect("piped").write_all(text.as_bytes()).map_err(|e| Error::Other(format!("job run --on: cannot write to git: {e}")))?;
    let out = child.wait_with_output().map_err(|e| Error::Other(format!("job run --on: cannot run git: {e}")))?;
    if !out.status.success() || out.stdout.len() < 12 {
        return err("job run --on: git hash-object failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout[..12]).into_owned())
}

/// Refuse a command whose first word (after options to `pixi run`, such as `-e NAME`) is a pixi task of the commit: pixi runs a task
/// in the folder of its manifest, which on the machine is the environment's folder, not the code. One word is shell text, never a task.
pub fn check_words(cwd: &Path, commit: &str, words: &[String]) -> Result<()> {
    let tasks = task_names(&manifest(&file_text(cwd, commit, "pixi.toml")?)?);
    if words.len() < 2 {
        return Ok(());
    }
    let mut i = 0;
    while i < words.len() && words[i].starts_with('-') {
        i += if ["-e", "--environment"].contains(&words[i].as_str()) { 2 } else { 1 };
    }
    match words.get(i) {
        Some(w) if tasks.contains(w) => err(format!(
            "job run --on: {w:?} is a task of pixi.toml: on the machine pixi would run it in the environment's folder, not in the code. Give the command itself, with $JOB_CODE for the code folder"
        )),
        _ => Ok(()),
    }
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

/// The earlier code folders of this repo that a new code folder could be made from.
struct Bases {
    /// The newest one that has its own file list (`.job_files`): the base.
    listed: Option<String>,
    /// The newest one without the list that is newer than the base: its untracked files cannot be told from stale tracked ones.
    unlisted: Option<String>,
}

/// The base among the probe's `base` and `bare` lines (newest first). Only a folder whose commit is in `cwd`'s repo counts:
/// another project's folder under the same root is not copied from.
fn choose_base(cwd: &Path, probe: &str) -> Result<Bases> {
    let mut found = Bases { listed: None, unlisted: None };
    for l in probe.lines() {
        let Some((kind, (b, c))) = l.split_once(' ').and_then(|(k, r)| Some((k, r.rsplit_once(' ')?))) else { continue };
        if !matches!(kind, "base" | "bare") || c.len() < 7 || !git_raw(cwd, &["cat-file", "-e", &format!("{c}^{{commit}}")])?.status.success() {
            continue;
        }
        if kind == "base" {
            found.listed = Some(b.to_string());
            break;
        }
        found.unlisted.get_or_insert_with(|| b.to_string());
    }
    Ok(found)
}

/// What [`prepare_code`] made or found on the machine.
#[derive(Debug)]
pub struct Prepared {
    /// The job's code folder there.
    pub code: String,
    /// The environment folder it lies in.
    pub env: String,
    /// The machine's thread count.
    pub threads: u32,
    /// How the environment stands, for the start message.
    pub note: String,
    /// The second pinned repos, their folders on the machine made.
    pub externals: Vec<External>,
}

/// Make the environment folder of `commit` and its code folder in it on the machine, each once (see the module's text). Refusals: see
/// [`env_of`]; and `program` not found there (see `program_check`), before anything is made.
pub fn prepare_code(ssh: &[&str], m: &Machine, cwd: &Path, commit: &str, words: &[String], program: Option<&Remote>, flags: &[RepoFlag]) -> Result<Prepared> {
    let short = &commit[..7];
    let EnvOf { key, files, scripts, from_code } = env_of(m, cwd, commit, words)?;
    let externals = externals_of(m, cwd, commit, &key, flags)?;
    let looks: String = externals
        .iter()
        .map(|x| format!("echo \"ext_{n} $R/{f}\"; [ ! -d \"$R/{f}\" ] || echo \"has_{n} 1\"\n", n = x.name.as_str(), f = x.folder_under_root()))
        .collect();
    let probe = PROBE.replace("__EXTERNALS__", &looks).replace("__STATE__", ENV_STATE).replace("__ROOT__", &remote_path(&m.root)).replace("__SHORT__", short).replace("__KEY__", &key).replace("__CHECK__", &program_check(m, program));
    let reply = ssh_run(ssh, m, &probe, Vec::new(), SSH_TIMEOUT)?;
    let got = answer(&reply, m)?;
    let need = |got: &std::collections::HashMap<String, String>, k: &str| {
        got.get(k).cloned().ok_or_else(|| Error::Other(format!("job run --on: unexpected answer from {}: no `{k}` line", m.ssh)))
    };
    let (code, env) = (need(&got, "code")?, need(&got, "env")?);
    let threads: u32 = need(&got, "threads")?.parse().map_err(|e| Error::Other(format!("job run --on: {} gave no thread count: {e}", m.ssh)))?;
    place_externals(ssh, m, &externals, &got)?;
    let done = |state: String, from: String| {
        let how = if state == "ready" {
            "installed before, reused".to_string()
        } else {
            let build = match &m.env_build {
                Some(b) => format!(", then builds with `{b}`"),
                // fallback: message text only; a machine without `env_build` builds nothing
                None => String::new(),
            };
            format!("not installed yet: the run installs it from pixi.lock{build}")
        };
        let set: String = from_code.iter().map(|k| format!("\njob run --on: {k} is set by the command from $JOB_CODE (the manifest's value would point at the environment folder)")).collect();
        let also: String = externals
            .iter()
            .map(|x| {
                let passed = if x.passed.is_empty() { String::new() } else { format!("; passed over {}", x.passed.join(", ")) };
                format!("\njob run --on: external {} at {} from {}{passed}", x.name.as_str(), &x.commit.as_str()[..7], x.repo.display())
            })
            .collect();
        Prepared { code: code.clone(), env: env.clone(), threads, note: format!("environment {env}: {how}{from}{set}{also}"), externals: externals.clone() }
    };
    if got.contains_key("exists") {
        let old = if got.contains_key("unlisted") {
            format!("; code folder {code} has no file list of its own (.job_files): an earlier `job` made it and may hold files of other commits (delete it to have it made again)")
        } else {
            String::new()
        };
        return Ok(done(need(&got, "state")?, old));
    }
    let bases = choose_base(cwd, &String::from_utf8_lossy(&reply.stdout))?;
    // the machine keeps the file list one name per line
    if git_out(cwd, &["ls-tree", "-r", "-z", "--name-only", commit])?.split('\0').any(|f| f.contains('\n')) {
        return err(format!("job run --on: commit {short} holds a file name with a line break: rename it, the machine lists the commit's files one per line"));
    }
    let tar = git_raw(cwd, &["archive", commit])?;
    if !tar.status.success() {
        return err(format!("job run --on: git archive {short} failed: {}", String::from_utf8_lossy(&tar.stderr).trim()));
    }
    let excludes: Vec<String> = files.iter().map(|f| format!("--exclude=/{f}")).collect();
    let copy = COPY
        .replace("__STATE__", ENV_STATE)
        .replace("__ROOT__", &remote_path(&m.root))
        .replace("__CODE__", &sq(&code))
        .replace("__ENV__", &sq(&env))
        // fallback: no base is an empty word; the start message then says the commit is unpacked alone
        .replace("__BASE__", &sq(bases.listed.as_deref().unwrap_or_default()))
        .replace("__FILES__", &[files.clone(), scripts.clone()].concat().join(" "))
        .replace("__SCRIPTS__", &scripts.join(" "))
        .replace("__EXCLUDES__", &excludes.join(" "))
        .replace("__COMMIT__", commit);
    let made = answer(&ssh_run(ssh, m, &copy, tar.stdout, SSH_TIMEOUT)?, m)?;
    let from = match (made.get("base"), &bases.unlisted) {
        (Some(b), newer) => {
            // fallback: message text only; no newer folder was passed over
            let passed = newer.as_ref().map(|n| format!("; the newer {n} has no file list of its own (.job_files), so nothing is copied from it")).unwrap_or_default();
            format!("; code folder made from {b} and commit {short} (of {b} only the files its commit did not hold){passed}")
        }
        (None, Some(n)) => format!(
            "; code folder made from commit {short} alone: files that earlier runs left in {n} (data, builds) are NOT carried into it, \
             as that folder has no list of its own commit's files (.job_files); copy by hand any the job needs"
        ),
        (None, None) => format!("; code folder made from commit {short} alone (no earlier code folder of this repo on the machine to copy untracked files from)"),
    };
    Ok(done(need(&made, "state")?, from))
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
    // the code by which a --check command there says its setup is broken, as a job on this PC gets it
    vars.push(format!("{SETUP_BROKEN_ENV}={SETUP_BROKEN_EXIT}"));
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
        vars.push(machine_var(k, v));
    }
    // after the machine's own `env`, which cannot say what code this is
    if let Some(commit) = asks.commit {
        vars.push(format!("JOB_COMMIT={commit} JOB_DIRTY=0"));
    }
    for x in asks.externals {
        vars.push(format!("{}={}", x.name.folder_var(), remote_path(&format!("{}/{}", m.root, x.folder_under_root()))));
    }
    if asks.score {
        vars.push(format!("{SCORE_ENV}=1"));
    }
    // the detached runner: `$1` is the run's folder; the exit code is written whole (renamed into place) once the command ends
    // the job's own pixi calls are the machine's pixi and read pixi's two variables, so none of them installs or solves either
    let run = match asks.env {
        Some(_) => format!(
            "export JOB_ENV=\"$E\" PIXI_FROZEN=true PIXI_NO_INSTALL=true PATH=\"$(dirname {pixi}):$PATH\"; nice -n {nice} {pixi} run --frozen --no-install --manifest-path \"$E/pixi.toml\" {inner}; c=$?",
            pixi = remote_path(&m.pixi)
        ),
        None => format!("nice -n {nice} {} run --frozen --no-install --manifest-path \"$JOB_CODE/pixi.toml\" {inner}; c=$?", remote_path(&m.pixi)),
    };
    let (setup, checks) = limit_lines(m, asks, &overridden, nice);
    let run = checks.iter().rev().fold(run, |run, k| format!("if {}; then {run}; else c={}; fi", k.call, k.fails_with));
    let runner = format!("{setup}{run}; echo $c > \"$1/exit.part\" && mv \"$1/exit.part\" \"$1/exit\"");
    // the `### job-link` lines are what `run::linklost` believes of this script
    let script = format!(
        "set -e; [ -n \"$J\" ] || {{ echo 'job run --on: no job ID for the run folder' >&2; exit {JOB_FAULT_EXIT}; }}; {}; mkdir -p \"$W\" && cd \"$W\" || exit {JOB_FAULT_EXIT}; export JOB_CODE={}; export {}; \
         echo \"### job-link $J reached\" >&2; \
         if [ ! -f \"$D/pid\" ]; then {FOLLOW_GUARD}; mkdir -p \"$D\"; {RUN_MARK}=\"$J\" setsid nohup bash -c {} job-run \"$D\" > \"$D/log\" 2>&1 < /dev/null & echo $! > \"$D/pid\"; \
         P=\"$(cat \"$D/pid\")\"; \
         else echo \"### following the run already started in $D\" >&2; P=\"$(cat \"$D/pid\")\"; \
         if grep -qsxzF \"{RUN_MARK}=$J\" \"/proc/$P/environ\"; then [ -f \"$D/exit\" ] || echo \"### job-link $J running\" >&2; else P=; fi; fi; \
         F=$((${{{LOG_FROM}:-0}}+1)); if [ -n \"$P\" ]; then tail -c +\"$F\" -F --pid=\"$P\" \"$D/log\" 2>/dev/null || true; else tail -c +\"$F\" \"$D/log\" || true; fi; \
         c=; [ ! -f \"$D/exit\" ] || c=\"$(cat \"$D/exit\")\" || c=; \
         case $c in \"\"|*[!0-9]*) ;; *) echo \"### job-link $J exit $c\" >&2; exit \"$c\" ;; esac; \
         echo \"### job-link $J lost\" >&2; echo \"### the run on this machine ended without writing its exit code ($D/exit is missing, empty or unreadable): it was killed, the machine restarted, or its disk filled\" >&2; exit {JOB_FAULT_EXIT}",
        run_dir_lines(m, project),
        remote_path(code_dir),
        vars.join(" "),
        sq(&runner),
    );
    let mut parts: Vec<String> = vec!["ssh".into()];
    parts.extend(SSH_OWN_OPTS.iter().map(|s| sq(s)));
    parts.extend(asks.alive.opts().iter().map(|s| sq(s)));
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

/// What a follower's command holds where the run would be started: where there is no run it says so and starts nothing.
const FOLLOW_GUARD: &str = r####"[ -z "${JOB_FOLLOW_ONLY-}" ] || { echo "### job-link $J not-found" >&2; echo "### no run of $J on this machine: nothing was started" >&2; exit 125; }"####;
/// The line before [`FOLLOW_GUARD`] in every detached script, as it stands in a job's `cmd`.
const START_TEST: &str = r#"[ ! -f "$D/pid" ]; then "#;
/// The shell variable by which a follower asks for the run's log from a byte offset on (the bytes it already holds).
const LOG_FROM: &str = "JOB_LOG_FROM";

/// [`reattach_command`] that only follows: where the machine has no run of `run_id`, it starts none and says so. A command
/// registered before the guard was in the script gets it put in; one that cannot take it is refused.
pub fn follow_command(cmd: &str, run_id: &str) -> Result<String> {
    let only = format!("'J={run_id}; JOB_FOLLOW_ONLY=1; '");
    let cmd = if cmd.matches(&only).count() == 1 { cmd.to_string() } else { reattach_command(cmd, run_id)?.replacen(&format!("'J={run_id}; '"), &only, 1) };
    if cmd.contains("JOB_FOLLOW_ONLY-") {
        return Ok(cmd);
    }
    if cmd.matches(START_TEST).count() != 1 {
        return err(format!("job reattach: the command of {run_id} cannot be made to follow without starting it: its script has no `{START_TEST}`"));
    }
    Ok(cmd.replacen(START_TEST, &format!("{START_TEST}{FOLLOW_GUARD}; "), 1))
}

/// The command that starts afresh what a follower's command (`cmd`, of run `run_id`) follows; None if it does not name that run once.
pub fn unfollow(cmd: &str, run_id: &str) -> Option<String> {
    let found: Vec<String> = [format!("'J={run_id}; '"), format!("'J={run_id}; JOB_FOLLOW_ONLY=1; '")].into_iter().filter(|p| cmd.matches(p.as_str()).count() == 1).collect();
    match found.as_slice() {
        [one] => Some(cmd.replacen(one.as_str(), RUN_ID_PART, 1)),
        _ => None,
    }
}

/// Whether the script in `cmd` says where it is in `### job-link` lines: one registered before it did has only its exit code.
pub fn says_where_it_is(cmd: &str) -> bool {
    cmd.contains(r####"echo "### job-link $J reached""####)
}

/// A [`follow_command`] that asks for the run's log from byte `from` on.
pub fn follow_from(cmd: &str, from: u64) -> String {
    cmd.replacen("JOB_FOLLOW_ONLY=1; '", &format!("JOB_FOLLOW_ONLY=1; {LOG_FROM}={from}; '"), 1)
}

/// The environment variable that marks every process of a run on a machine with its job's ID: the runner is started with it, so
/// whatever it starts carries it, in any process group or session.
const RUN_MARK: &str = "JOB_RUN_ID";
/// How long the processes of a stopped run get to end after TERM, and after KILL, in tenths of a second.
const TERM_WAIT_TENTHS: u32 = 50;
const KILL_WAIT_TENTHS: u32 = 30;

/// What stopping a run on a machine came to.
#[derive(Debug, PartialEq, Eq)]
pub enum RemoteStop {
    /// `count` processes of the run were there; none is left.
    Ended { count: u32 },
    /// No process of the run was on the machine.
    AlreadyEnded,
    /// `count` processes (`pids`) are still alive after KILL.
    Left { count: u32, pids: Vec<u32> },
    /// The machine could not be asked, or did not give an answer: the run may still be going.
    Unreachable { why: String },
}

impl RemoteStop {
    /// Whether no process of the run is known to be gone for certain.
    pub fn failed(&self) -> bool {
        matches!(self, RemoteStop::Left { .. } | RemoteStop::Unreachable { .. })
    }

    /// The sentence for the job's log and record: what happened on machine `m`, and for a failure the one command that ends the
    /// run `run_id`'s processes.
    pub fn say(&self, m: &str, ssh: &str, run_id: &str) -> String {
        match self {
            RemoteStop::Ended { count } => format!("ended {count} processes of the run (TERM, then KILL to what stayed); none is left"),
            RemoteStop::AlreadyEnded => "no process of the run was left there".to_string(),
            RemoteStop::Left { count, pids } => {
                let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
                format!("{count} processes of the run are still alive on {m}; end them with `ssh {ssh} kill -KILL {}`", pids.join(" "))
            }
            RemoteStop::Unreachable { why } => format!(
                "the run may still be going on {m}, which could not be asked ({why}); end it with `ssh {ssh} 'kill -KILL $(grep -lzsxF {RUN_MARK}={run_id} /proc/[0-9]*/environ | cut -d/ -f3)'`"
            ),
        }
    }
}

/// The machine's script that ends a run and says what is left. A process is the run's when it carries [`RUN_MARK`] with this ID, or
/// is in the session of one that does, or in the session of the run's runner (known by its command line, which names the run's
/// folder): the session catches a program that cleared its environment, the mark one that left the session. Not found: a process
/// that did both, or one that made itself unreadable. TERM, then KILL, then the answer: `stop already`, `stop ended N`, or
/// `stop left PID...`.
const STOP_SCRIPT: &str = r####"probe=$(JOB_PROBE=1 bash -c 'grep -lzsxF JOB_PROBE=1 /proc/self/environ')
[ -n "$probe" ] || { echo "cannot read the environment of its own processes, so cannot find the run's" >&2; exit 1; }
me=$(ps -o sid= -p $$ | tr -d ' ')
sids=
p=$(cat "$D/pid" 2>/dev/null)
if [ -n "$p" ] && grep -qzxF -- "$D" "/proc/$p/cmdline" 2>/dev/null; then sids=" $p"; fi
scan() {
    marked=" $(grep -lzsxF "__MARK__=$J" /proc/[0-9]*/environ | cut -d/ -f3 | tr '\n' ' ')"
    table=$(ps -u "$(id -u)" -o pid=,sid=,stat=) || { echo "cannot list the processes" >&2; exit 1; }
    while read -r pid sid stat; do
        case "$marked" in *" $pid "*) [ "$sid" = "$me" ] || sids="$sids $sid" ;; esac
    done <<< "$table"
    found=
    while read -r pid sid stat; do
        case "$stat" in Z*) continue ;; esac
        case "$marked" in *" $pid "*) found="$found $pid"; continue ;; esac
        case "$sids " in *" $sid "*) found="$found $pid" ;; esac
    done <<< "$table"
}
scan
[ -n "$found" ] || { echo "stop already"; exit 0; }
n=$(echo $found | wc -w)
kill -TERM $found 2>/dev/null
kill -CONT $found 2>/dev/null
for ((i = 0; i < __TERM_WAIT__; i++)); do
    sleep 0.1; scan; [ -n "$found" ] || break
done
for ((i = 0; i < __KILL_WAIT__; i++)); do
    [ -n "$found" ] || break
    kill -KILL $found 2>/dev/null
    sleep 0.1; scan
done
if [ -n "$found" ]; then echo "stop left$found"; else echo "stop ended $n"; fi
"####;

/// The outcome in the machine's answer to [`STOP_SCRIPT`].
fn stop_answer(said: &str) -> Option<RemoteStop> {
    let words: Vec<&str> = said.lines().last()?.split_whitespace().collect();
    match words.as_slice() {
        ["stop", "already"] => Some(RemoteStop::AlreadyEnded),
        ["stop", "ended", n] => Some(RemoteStop::Ended { count: n.parse().ok()? }), // fallback: an unreadable answer becomes Unreachable
        ["stop", "left", pids @ ..] if !pids.is_empty() => {
            let pids: Vec<u32> = pids.iter().map(|p| p.parse()).collect::<std::result::Result<_, _>>().ok()?; // fallback: an unreadable answer becomes Unreachable
            Some(RemoteStop::Left { count: u32::try_from(pids.len()).ok()?, pids }) // fallback: an unreadable answer becomes Unreachable
        }
        _ => None,
    }
}

/// End every process of the detached run of job `run_id` on machine `m`, and say what is left.
pub fn stop_remote(ssh: &[&str], m: &Machine, project: &str, run_id: &str) -> RemoteStop {
    let body = STOP_SCRIPT.replace("__MARK__", RUN_MARK).replace("__TERM_WAIT__", &TERM_WAIT_TENTHS.to_string()).replace("__KILL_WAIT__", &KILL_WAIT_TENTHS.to_string());
    let script = format!("J={}; {}; export J D; exec bash -c {}", sq(run_id), run_dir_lines(m, project), sq(&body));
    // inside the stopping job's own time limit (the back-end ends its runner 35 s after the stop)
    let r = match ssh_run(ssh, m, &script, Vec::new(), Duration::from_secs(25)) {
        Ok(r) => r,
        Err(e) => return RemoteStop::Unreachable { why: e.to_string() },
    };
    let said = String::from_utf8_lossy(&r.stdout);
    match stop_answer(&said) {
        Some(s) if r.code == Some(0) => s,
        _ => RemoteStop::Unreachable { why: format!("ssh exit {}: {} {}", code_text(r.code), String::from_utf8_lossy(&r.stderr).trim(), said.trim()) },
    }
}

/// Whether the `--on` job `me` may start among all job records `jobs`: it waits while another job runs on its machine, and until it is
/// first in line (by the time it joined the queue) among the machine's waiting jobs that do not `--share`.
pub fn queue_state(jobs: &[JobRecord], me: &JobRecord) -> (bool, Option<String>) {
    let on = me.str("on").expect("the runner asks for an --on job, whose record has `on`");
    let mine: Vec<&JobRecord> = jobs.iter().filter(|j| j.str("on") == Some(on) && j.id() != me.id()).collect();
    let busy: Vec<&str> = mine.iter().filter(|j| matches!(lane_of(j.state()), Some(Lane::Running | Lane::Paused)) && !crate::run::linklost::run_ended(j)).map(|j| j.id()).collect();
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
        let mut jobs = super::jobscan::runner_jobs(state, None)?.jobs;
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

/// A fetch that failed because the link did: the files are still on the machine, so it is tried again.
#[derive(Debug)]
pub struct LinkDown(pub String);

/// Why a fetch failed.
enum FetchFault {
    Link(String),
    Other(Error),
}

impl From<Error> for FetchFault {
    fn from(e: Error) -> Self {
        FetchFault::Other(e)
    }
}

/// rsync's exit codes for a broken connection: socket I/O (10), the data stream cut (12), timeouts (30, 35) and ssh's own 255.
const RSYNC_LINK_CODES: [i32; 5] = [10, 12, 30, 35, crate::core::exit_cause::SSH_ERROR as i32];

/// After a run: only one that ended `done` is fetched; a failed fetch makes the job `failed`, with the cause. The names of the files
/// fetched are written at the end of `log`. `machines`: the machine list file and the `never_on` names.
pub fn fetch_if_done(ssh: &[&str], rsync: &[&str], machines: (&Path, &[String], SshAlive), rec: &JobRecord, state: &str, note: Option<String>, log: &mut dyn Write) -> std::result::Result<Ended, LinkDown> {
    let patterns: Vec<String> = match rec.get("fetch").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        // fallback: a record without --fetch has no patterns to fetch
        None => Vec::new(),
    };
    let on_name = rec.str("on").unwrap_or("?"); // fallback: message text only; a fetching record always has `on`
    if state != "done" || patterns.is_empty() {
        return Ok(Ended { state: state.into(), note, fetched: None });
    }
    match fetch_results(ssh, rsync, machines, rec, &patterns, log) {
        Ok(files) => Ok(Ended { state: state.into(), note, fetched: Some(files) }),
        Err(FetchFault::Link(why)) => Err(LinkDown(why)),
        Err(FetchFault::Other(e)) => Ok(Ended { state: "failed".into(), note: Some(format!("fetch from {} failed: {e}", on_name)), fetched: None }),
    }
}

/// rsync `<code_dir>/results/GLOB` from the machine to `--fetch-to` (default `results/` of the job's cwd) for each pattern; the files
/// fetched, named at the end of `log`.
fn fetch_results(ssh: &[&str], rsync: &[&str], machines: (&Path, &[String], SshAlive), rec: &JobRecord, patterns: &[String], log: &mut dyn Write) -> std::result::Result<Vec<String>, FetchFault> {
    let on = rec.str("on").ok_or_else(|| Error::Record(format!("{}: --fetch without `on`", rec.id())))?;
    let (file, never_on, alive) = machines;
    let m = machine_for(file, never_on, on)?;
    let code_dir = rec.str("code_dir").ok_or_else(|| Error::Record(format!("{}: --fetch without `code_dir`", rec.id())))?;
    let cwd = rec.str("cwd").ok_or_else(|| Error::Record(format!("{}: no `cwd`", rec.id())))?;
    let dest: PathBuf = match rec.str("fetch_to").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => Path::new(cwd).join("results"),
    };
    std::fs::create_dir_all(&dest).map_err(|e| Error::io("create", &dest, e))?;
    let e_arg = ssh.iter().chain(SSH_OWN_OPTS.iter()).map(|s| sq(s)).chain(alive.opts().iter().map(|s| sq(s))).collect::<Vec<_>>().join(" ");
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
            let why = format!("fetch of {g:?} from {on} failed (rsync exit {}): {tail}", code_text(r.status.code()));
            return Err(if r.status.code().is_some_and(|c| RSYNC_LINK_CODES.contains(&c)) { FetchFault::Link(why) } else { FetchFault::Other(Error::Other(why)) });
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

    /// A machine whose pixi runs the command as given, and a shell runner that calls the stand-in ssh; for the detached-run tests.
    #[cfg(target_os = "linux")]
    fn detached_fx(name: &str) -> (Fx, Machine, PathBuf, impl Fn(&str, &str) -> std::process::Output) {
        let f = fx(name);
        let remote = f.dir.join("remote_home");
        fake_ssh(&f.dir, "remote", &remote);
        let m = Machine { ssh: "remote".into(), ..f.machine() };
        std::fs::create_dir_all(remote.join(".pixi/bin")).unwrap();
        crate::core::exe::write_exe(&remote.join(".pixi/bin/pixi"), "#!/bin/bash\nshift 5\nexec \"$@\"\n", 0o755).unwrap();
        let wrap = format!("ssh() {{ bash {} \"$@\"; }}; ", f.ssh.display());
        let run = move |cmd: &str, id: &str| Command::new("bash").arg("-c").arg(format!("{wrap}{cmd}")).env("JOB_ID", id).output().unwrap();
        (f, m, remote, run)
    }

    /// `cmd` in a process group of its own, the group killed (the ssh link dropping) once the run's log in `run_dir` has the line
    /// `up`: a condition, not a time, since under load the run may take longer than any fixed wait to start.
    #[cfg(target_os = "linux")]
    fn dropped_link(cmd: &str, run_dir: &Path) -> String {
        format!(
            "export -f ssh; setsid bash -c {} & p=$!; for _ in $(seq 600); do grep -qsx up {} && break; sleep 0.05; done; kill -KILL -- -$p; wait",
            sq(cmd),
            sq(&run_dir.join("log").display().to_string())
        )
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_lost_link_leaves_the_run_going_and_reattaching_follows_it_to_its_exit_code() {
        let (_f, m, remote, run) = detached_fx("on_detach");
        let id = "1220-102800-aaaa";
        let go = remote.join("go");
        let work = format!("echo up; until [ -e {} ]; do sleep 0.05; done; echo second; exit 3", sq(&go.display().to_string()));
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &[work], 5, &Asks::default());
        let d = remote.join("w/proj/.job").join(id);
        // the link drops: the local ssh call and its follower are killed, the run on the machine is not
        let lost = run(&dropped_link(&cmd, &d), id);
        assert_ne!(lost.status.code(), Some(3));
        assert!(d.join("pid").exists() && !d.join("exit").exists(), "the run is still going: {}{}", String::from_utf8_lossy(&lost.stdout), String::from_utf8_lossy(&lost.stderr));
        // a new job follows the same run: its whole log, then its exit code
        let again = reattach_command(&cmd, id).unwrap();
        std::fs::write(&go, "").unwrap();
        let r = run(&again, "1220-110000-bbbb");
        let out = String::from_utf8_lossy(&r.stdout).to_string();
        assert_eq!(r.status.code(), Some(3), "{out}{}", String::from_utf8_lossy(&r.stderr));
        assert!(String::from_utf8_lossy(&r.stderr).contains("following the run already started") && out.contains("up\nsecond"), "{out}");
        assert_eq!(std::fs::read_to_string(d.join("exit")).unwrap().trim(), "3");
        assert!(!remote.join("w/proj/.job/1220-110000-bbbb").exists(), "the follower starts no run of its own");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_run_gone_without_its_exit_code_fails_with_that_cause_and_a_stop_ends_the_run_on_the_machine() {
        let (f, m, remote, run) = detached_fx("on_gone");
        let id = "1220-102800-cccc";
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &["echo up; sleep 30".into()], 5, &Asks::default());
        let d = remote.join("w/proj/.job").join(id);
        let _ = run(&dropped_link(&cmd, &d), id);
        let pid: i32 = std::fs::read_to_string(d.join("pid")).unwrap().trim().parse().unwrap();
        let alive = |p: i32| std::path::Path::new(&format!("/proc/{p}")).exists();
        assert!(alive(pid));
        let ssh = f.ssh();
        assert!(matches!(stop_remote(&ssh, &m, "proj", id), RemoteStop::Ended { .. }));
        for _ in 0..50 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!alive(pid), "the stop ends the run on the machine");
        let r = run(&reattach_command(&cmd, id).unwrap(), "1220-110000-dddd");
        assert_eq!(r.status.code(), Some(125), "a lost run is the job tool's fault, not a check's no");
        assert!(String::from_utf8_lossy(&r.stderr).contains("ended without writing its exit code"));
        assert_eq!(stop_remote(&ssh, &m, "proj", "1220-000000-none"), RemoteStop::AlreadyEnded);
    }

    #[test]
    fn a_command_registered_before_the_follow_guard_gets_it_so_reattach_starts_nothing() {
        let old = format!(r#"ssh node1 {RUN_ID_PART}'W=x; if [ ! -f "$D/pid" ]; then mkdir -p "$D"; fi'"#);
        let got = follow_command(&old, "1221-173917-5e74").unwrap();
        assert!(got.contains(r####"[ ! -f "$D/pid" ]; then [ -z "${JOB_FOLLOW_ONLY-}" ] || { echo "### job-link $J not-found" >&2;"####) && got.contains("JOB_FOLLOW_ONLY=1; '"), "{got}");
        assert_eq!(follow_command(&got, "1221-173917-5e74").unwrap(), got);
        assert!(follow_command(&format!("ssh node1 {RUN_ID_PART}'run'"), "1221-173917-5e74").is_err(), "a script that cannot take the guard is refused");
    }

    #[test]
    fn a_link_lost_job_whose_run_has_ended_no_longer_holds_its_machine() {
        let j = |s: &str| JobRecord::parse(s).unwrap();
        let me = j(r#"{"id":"b","on":"node1","state":"waiting","queued_at":2}"#);
        let holds = j(r#"{"id":"a","on":"node1","state":"link-lost","link":{"dropped_at":1,"attempts":1,"events":[]}}"#);
        let ended = j(r#"{"id":"a","on":"node1","state":"link-lost","link":{"dropped_at":1,"run_exit":0,"attempts":1,"events":[]}}"#);
        assert!(!queue_state(&[holds], &me).0);
        assert!(queue_state(&[ended], &me).0);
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
        #[cfg(target_os = "linux")] // read by the Linux-only tests alone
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
        std::fs::write(repo.join("pixi.toml"), "name = \"one\"\n").unwrap();
        std::fs::write(repo.join("pixi.lock"), "lock one\n").unwrap();
        std::fs::write(repo.join("run.py"), "print(1)\n").unwrap();
        sh(&repo, "git", &["add", "-A"]);
        sh(&repo, "git", &["commit", "-qm", "one"]);
        sh(&repo, "git", &["remote", "add", "origin", bare.to_str().unwrap()]);
        sh(&repo, "git", &["push", "-q", "origin", "main"]);
        #[cfg(target_os = "linux")]
        let pushed = sh(&repo, "git", &["rev-parse", "HEAD"]);
        let ssh = fake_ssh(&dir, "node1", &home);
        Fx {
            dir,
            home,
            repo,
            cfg,
            ssh,
            #[cfg(target_os = "linux")]
            pushed,
        }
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
            prepare_code(&self.ssh(), &self.machine(), &self.repo, commit, &[], None, &[])
        }

        /// A hand-made `h_base` folder on the machine at the pushed commit.
        #[cfg(target_os = "linux")]
        fn base(&self) -> PathBuf {
            let base = self.home.join("w/h_base");
            std::fs::create_dir_all(base.join("results")).unwrap();
            std::fs::write(base.join("results/old.json"), "{}").unwrap();
            std::fs::write(base.join("pixi.toml"), "name = \"one\"\n").unwrap();
            std::fs::write(base.join("run.py"), "old\n").unwrap();
            std::fs::write(base.join("built.so"), "compiled\n").unwrap();
            std::fs::write(base.join(".job_commit"), format!("{}\n", self.pushed)).unwrap();
            std::fs::write(base.join(".job_files"), format!("{}\npixi.lock\npixi.toml\nrun.py\n", base.display())).unwrap();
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

    /// Every file under `dir` with its content or link target, to tell whether anything there changed.
    #[cfg(target_os = "linux")]
    fn listing(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                let meta = std::fs::symlink_metadata(&p).unwrap();
                if meta.file_type().is_symlink() {
                    out.push((p.clone(), format!("-> {}", std::fs::read_link(&p).unwrap().display())));
                } else if meta.is_dir() {
                    todo.push(p);
                } else {
                    out.push((p.clone(), std::fs::read_to_string(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn the_code_folder_lies_in_its_environment_folder_without_a_manifest_and_an_old_folder_is_only_read() {
        let f = fx("on_copy");
        let base = f.base();
        let before = listing(&base);
        let p = f.prepared(&f.pushed).unwrap();
        let (d, env) = (PathBuf::from(&p.code), PathBuf::from(&p.env));
        assert!(env.parent() == Some(&f.home.join("w")) && env.file_name().unwrap().to_str().unwrap().starts_with("env_"), "{env:?}");
        assert_eq!(d, env.join("code").join(format!("h_{}", &f.pushed[..7])));
        assert_eq!(std::fs::read_to_string(d.join("run.py")).unwrap(), "print(1)\n", "the commit over the copy");
        assert_eq!(std::fs::read_to_string(d.join("built.so")).unwrap(), "compiled\n", "the copy's other files stay");
        assert!(!d.join("pixi.toml").exists() && !d.join("pixi.lock").exists(), "a pixi call in the code must find the environment folder's manifest");
        assert!(!d.join(".pixi").exists() && !d.join("results").exists(), "neither the old environment's link nor results/ is copied");
        assert_eq!(std::fs::read_to_string(env.join("pixi.toml")).unwrap(), "name = \"one\"\n");
        assert_eq!(std::fs::read_to_string(env.join("pixi.lock")).unwrap(), "lock one\n");
        assert!(!env.join(".ready").exists() && !env.join(".pixi").exists(), "nothing is taken from the old folder's environment: the run installs one");
        assert!(p.note.contains("not installed yet") && p.note.contains(&format!("made from {} and commit", base.display())), "{}", p.note);
        assert_eq!(std::fs::read_to_string(d.join(".job_commit")).unwrap().trim(), f.pushed);
        assert!(p.threads >= 1);
        assert_eq!(listing(&base), before, "the old folder is untouched");
        let again = f.prepared(&f.pushed).unwrap();
        assert_eq!((again.code, again.env), (p.code, p.env), "a second run reuses both folders");
        let left: Vec<_> = std::fs::read_dir(f.home.join("w")).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n.to_str().unwrap().starts_with('.')).collect();
        assert!(left.is_empty(), "no temporary folder is left: {left:?}");
    }

    // Seen 2 Jan 2027: one branch's test files ran in every later gate of branches that do not hold them.
    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_the_new_commit_no_longer_holds_is_not_carried_into_its_code_folder() {
        let f = fx("on_stale");
        std::fs::create_dir_all(f.repo.join("sub/deep")).unwrap();
        std::fs::write(f.repo.join("a.txt"), "a\n").unwrap();
        std::fs::write(f.repo.join("sub/deep/gone é x.txt"), "gone\n").unwrap();
        let a = f.commit("kept.txt", "kept\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let old = PathBuf::from(f.prepared(&a).unwrap().code);
        std::fs::write(old.join("data.bin"), "untracked\n").unwrap();
        std::fs::remove_file(f.repo.join("a.txt")).unwrap();
        std::fs::remove_dir_all(f.repo.join("sub")).unwrap();
        let b = f.commit("b.txt", "b\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let p = f.prepared(&b).unwrap();
        let new = PathBuf::from(&p.code);
        for (file, text) in [("b.txt", "b\n"), ("kept.txt", "kept\n"), ("run.py", "print(1)\n"), ("data.bin", "untracked\n")] {
            assert_eq!(std::fs::read_to_string(new.join(file)).unwrap(), text, "{file}");
        }
        assert!(!new.join("a.txt").exists() && !new.join("sub").exists(), "files of the base's commit that the new one does not hold are gone, with the folders they leave empty");
        assert!(old.join("a.txt").exists() && old.join("sub/deep/gone é x.txt").exists(), "the base is only read");
        assert!(p.note.contains(&format!("made from {} and commit", old.display())), "{}", p.note);
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_code_folder_without_a_file_list_is_no_base_and_its_reuse_is_warned_of() {
        let f = fx("on_unlisted");
        let base = f.base();
        // as a `job` from before the lists leaves it: the list of the folder it was copied from
        std::fs::write(base.join(".job_files"), "/elsewhere/h_0000000\nrun.py\n").unwrap();
        let p = f.prepared(&f.pushed).unwrap();
        let d = PathBuf::from(&p.code);
        assert!(!d.join("built.so").exists() && d.join("run.py").exists(), "nothing is copied from a folder whose tracked files are unknown");
        let lost = format!("alone: files that earlier runs left in {} (data, builds) are NOT carried into it, as that folder has no list of its own commit's files (.job_files); copy by hand any the job needs", base.display());
        assert!(p.note.contains(&lost), "{}", p.note);
        assert!(!f.prepared(&f.pushed).unwrap().note.contains("may hold files of other commits"), "a folder with its list is reused without a warning");
        std::fs::remove_file(d.join(".job_files")).unwrap();
        let again = f.prepared(&f.pushed).unwrap();
        assert!(again.note.contains(&format!("{} has no file list of its own (.job_files): an earlier `job` made it and may hold files of other commits", d.display())), "{}", again.note);
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_to_remove_behind_a_link_out_of_the_code_folder_is_refused_and_left() {
        let f = fx("on_link");
        std::fs::create_dir_all(f.repo.join("sub")).unwrap();
        std::fs::write(f.repo.join("sub/x.txt"), "x\n").unwrap();
        let a = f.commit("kept.txt", "kept\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let old = PathBuf::from(f.prepared(&a).unwrap().code);
        let outside = f.dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x.txt"), "precious\n").unwrap();
        std::fs::remove_dir_all(old.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, old.join("sub")).unwrap();
        std::fs::remove_dir_all(f.repo.join("sub")).unwrap();
        let b = f.commit("b.txt", "b\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let e = text(f.prepared(&b));
        assert!(e.contains("sub/x.txt") && e.contains("link out of the code folder"), "{e}");
        assert_eq!(std::fs::read_to_string(outside.join("x.txt")).unwrap(), "precious\n");
    }

    // A `job` from before the lists copies the base, its list too, and unpacks another commit over it.
    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_that_holds_another_folders_list_is_no_base() {
        let f = fx("on_copied");
        let own = PathBuf::from(f.prepared(&f.pushed).unwrap().code);
        let old_job = f.commit("b.txt", "b\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let copy = own.with_file_name(format!("h_{}", &old_job[..7]));
        sh(&f.dir, "cp", &["-a", own.to_str().unwrap(), copy.to_str().unwrap()]);
        std::fs::write(copy.join(".job_commit"), format!("{old_job}\n")).unwrap();
        // newer than `own`, and holding a file that no list names
        std::fs::write(copy.join("stale.txt"), "of an earlier commit\n").unwrap();
        let next = f.commit("c.txt", "c\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let p = f.prepared(&next).unwrap();
        assert!(!Path::new(&p.code).join("stale.txt").exists(), "{}", p.note);
        assert!(p.note.contains(&format!("made from {} and commit", own.display())), "{}", p.note);
        assert!(p.note.contains(&format!("the newer {} has no file list of its own", copy.display())), "{}", p.note);
    }

    // The machine's list holds one name per line, so such a name would be two others there.
    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_name_with_a_line_break_is_refused_and_no_code_folder_is_made() {
        let f = fx("on_newline");
        let bad = f.commit("two\nlines.txt", "x\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let e = text(f.prepared(&bad));
        assert!(e.contains("holds a file name with a line break"), "{e}");
        assert_eq!(std::fs::read_dir(f.home.join("w")).unwrap().count(), 0, "a refused run makes nothing");
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_the_machine_does_not_have_is_refused_before_the_code_is_copied() {
        let f = fx("on_program");
        let name = |n: &str| Remote::Name { name: n.into(), env: "default".into() };
        let with = |c: &str, p: Remote| prepare_code(&f.ssh(), &f.machine(), &f.repo, c, &[], Some(&p), &[]);
        let path_refusal = "/no/such/prog: not found or not executable on machine node1";
        // a new environment: a full path is checked, a bare name cannot be
        let e = text(with(&f.pushed, Remote::Path("/no/such/prog".into())));
        assert!(e.contains(path_refusal), "{e}");
        assert_eq!(std::fs::read_dir(f.home.join("w")).unwrap().count(), 0, "a refused run makes nothing");
        let p = with(&f.pushed, name("nosuchprog")).unwrap();
        // stand in for the install the run would have made
        let bin = Path::new(&p.env).join(".pixi/envs/default/bin");
        std::fs::create_dir_all(&bin).unwrap();
        sh(&bin, "sh", &["-c", "printf '#!/bin/sh\\n' > in-env && chmod +x in-env"]);
        std::fs::create_dir(Path::new(&p.env).join(".ready")).unwrap();
        let next = f.commit("run.py", "two");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let e = text(with(&next, name("nosuchprog")));
        assert!(e.contains(&format!("nosuchprog not found on the job's PATH on machine node1 (PATH={}:", bin.display())) && e.contains("first 3 entries)"), "{e}");
        let e = text(with(&next, Remote::Path("/no/such/prog".into())));
        assert!(e.contains(path_refusal), "{e}");
        let code = Path::new(&p.env).join("code").join(format!("h_{}", &next[..7]));
        assert!(!code.exists(), "a refused run copies nothing");
        for ok in [name("in-env"), name("sh"), name("cd"), Remote::Path("/bin/sh".into())] {
            with(&next, ok.clone()).unwrap_or_else(|e| panic!("{ok:?}: {e}"));
        }
        assert!(code.join("run.py").exists());
    }

    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn with_no_earlier_code_folder_the_commit_alone_is_unpacked_and_the_note_says_so() {
        let f = fx("on_nobase");
        let p = f.prepared(&f.pushed).unwrap();
        assert!(Path::new(&p.code).join("run.py").exists() && p.note.contains("alone (no earlier code folder"), "{}", p.note);
        // the next commit copies from that one, a code folder of the new layout
        std::fs::write(Path::new(&p.code).join("data.bin"), "untracked\n").unwrap();
        let next = f.commit("run.py", "print(2)\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let q = f.prepared(&next).unwrap();
        assert_eq!(std::fs::read_to_string(Path::new(&q.code).join("data.bin")).unwrap(), "untracked\n");
        assert_eq!(std::fs::read_to_string(Path::new(&q.code).join("run.py")).unwrap(), "print(2)\n");
        assert!(q.env == p.env && q.code != p.code, "the same environment files: one environment, a code folder each");
    }

    // Linux only: the stand-in ssh runs the scripts of a cluster machine (`nproc`, GNU tools)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_machine_root_that_is_not_there_is_refused_by_name() {
        let f = fx("on_noroot");
        std::fs::write(&f.cfg, "[node1]\nssh = \"node1\"\nroot = \"~/nowhere\"\n").unwrap();
        assert!(text(f.prep(&f.pushed)).contains("nowhere on the machine"), "{}", text(f.prep(&f.pushed)));
    }

    // Finding 1 of the review of 25 Dec 2026: a change of pixi.toml alone kept the environment, which a pixi call in the job then reinstalled.
    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_change_of_the_manifest_or_of_the_lock_gets_an_environment_of_its_own() {
        let f = fx("on_env");
        f.base();
        let one = f.prepared(&f.pushed).unwrap();
        let manifest = f.commit("pixi.toml", "name = \"one\"\n[tasks]\nnew = \"python new.py\"\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let two = f.prepared(&manifest).unwrap();
        assert_ne!(two.env, one.env, "pixi.toml is part of the environment's name");
        assert_eq!(std::fs::read_to_string(Path::new(&two.env).join("pixi.toml")).unwrap(), "name = \"one\"\n[tasks]\nnew = \"python new.py\"\n");
        let lock = f.commit("pixi.lock", "lock two\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let three = f.prepared(&lock).unwrap();
        assert!(three.env != one.env && three.env != two.env);
    }

    // Finding 4: an editable path package made a second commit with an equal lock import the first commit's code.
    #[test]
    fn a_lock_that_installs_a_package_from_a_path_is_refused_naming_it() {
        let f = fx("on_pathpkg");
        assert_eq!(path_package("packages:\n- conda: https://x/linux-64/numpy-2.3.0-h1_0.conda\n- pypi: https://files.x/a.whl\n- pypi: git+https://x/y.git\n"), None);
        assert_eq!(path_package("environments:\n      - pypi: ./\npackages:\n- pypi: ./\n  name: mine\n  editable: true\n").as_deref(), Some("./"));
        assert_eq!(path_package("- conda: .\n  name: mine\n").as_deref(), Some("."));
        std::fs::write(f.repo.join("pixi.lock"), "packages:\n- pypi: ./sub/pkg\n  name: mine\n  editable: true\n").unwrap();
        sh(&f.repo, "git", &["add", "-A"]);
        sh(&f.repo, "git", &["commit", "-qm", "path"]);
        let at = sh(&f.repo, "git", &["rev-parse", "HEAD"]);
        let e = text(f.prep(&at));
        assert!(e.contains("installs a package from the path \"./sub/pkg\"") && e.contains("not supported"), "{e}");
        assert!(!f.home.join("w").read_dir().unwrap().any(|_| true), "nothing was made on the machine");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_commit_without_pixi_lock_or_pixi_toml_is_refused() {
        let f = fx("on_nolock");
        f.base();
        std::fs::remove_file(f.repo.join("pixi.lock")).unwrap();
        let bare = f.commit("run.py", "print(4)\n");
        assert!(text(f.prep(&bare)).contains("has no pixi.lock"));
        std::fs::write(f.repo.join("pixi.lock"), "lock one\n").unwrap();
        std::fs::remove_file(f.repo.join("pixi.toml")).unwrap();
        let bare = f.commit("run.py", "print(5)\n");
        assert!(text(f.prep(&bare)).contains("has no pixi.toml"));
    }

    // What is built by hand (the PET project's compiled kernels) was absent from a new environment without a word.
    // Linux only: runs the probe script of a cluster machine (Linux) and uses /dev/shm
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_to_build_from_needs_env_build_and_is_copied_into_an_environment_of_its_own() {
        let f = fx("on_ext");
        let cfg = "[node1]\nssh = \"node1\"\nroot = \"~/w\"\nenv_files = [\"pixi.toml\", \"pixi.lock\", \"extra_env\"]\n";
        std::fs::write(&f.cfg, cfg).unwrap();
        let base = f.base();
        std::fs::create_dir_all(base.join("extra_env")).unwrap();
        std::fs::write(base.join("extra_env/stale.so"), "built from another source\n").unwrap();
        assert!(f.prep(&f.pushed).is_ok(), "a commit without the folder has nothing to build");
        std::fs::create_dir_all(f.repo.join("extra_env")).unwrap();
        let at = f.commit("extra_env/lib.rs", "a\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let e = text(f.prep(&at));
        assert!(e.contains("holds extra_env") && e.contains("built by hand") && e.contains("`env_build`"), "{e}");
        std::fs::write(&f.cfg, format!("{cfg}env_build = \"make -C extra_env\"\n")).unwrap();
        assert_eq!(f.machine().env_build.as_deref(), Some("make -C extra_env"));
        let p = f.prepared(&at).unwrap();
        assert_eq!(std::fs::read_to_string(Path::new(&p.env).join("extra_env/lib.rs")).unwrap(), "a\n", "the environment folder holds what it is built from");
        assert!(p.note.contains("then builds with `make -C extra_env`"), "{}", p.note);
        assert!(!Path::new(&p.code).join("extra_env/stale.so").exists(), "nothing built from another source comes with the copy");
        assert_eq!(std::fs::read_to_string(Path::new(&p.code).join("extra_env/lib.rs")).unwrap(), "a\n");
        let same = f.commit("run.py", "print(3)\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        assert_eq!(f.prepared(&same).unwrap().env, p.env, "a change outside the listed paths keeps the environment");
        let changed = f.commit("extra_env/lib.rs", "b\n");
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        assert_ne!(f.prepared(&changed).unwrap().env, p.env, "a change in the folder gets an environment of its own");
        std::fs::write(&f.cfg, format!("{cfg}env_build = \"make -C extra_env -j2\"\n")).unwrap();
        assert_ne!(f.prepared(&same).unwrap().env, p.env, "so does another build command");
    }

    // The review of the second build: activation scripts and variables set from the manifest's folder stopped working without an error.
    #[test]
    fn activation_that_needs_the_manifest_beside_the_code_is_refused_naming_it() {
        let none = |_: &str| -> Result<Option<Blob>> { Ok(None) };
        let files = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let m = |t: &str| manifest(t).unwrap();
        let plain = files(&["pixi.toml", "pixi.lock"]);
        assert_eq!(activation_fault(&m("[workspace]\nname = \"x\"\n[activation.env]\nA = \"1\"\n"), &plain, &[], &none), Ok(Activation::default()));
        let scripts = m("[activation]\nscripts = [\"./tools/setup.sh\"]\n");
        assert!(activation_fault(&scripts, &plain, &[], &none).unwrap_err().contains("activation script \"tools/setup.sh\""));
        assert_eq!(activation_fault(&scripts, &files(&["pixi.toml", "pixi.lock", "tools"]), &[], &none), Ok(Activation::default()), "a script under env_files is copied to the environment's folder");
        assert!(activation_fault(&m("[feature.g.activation]\nscripts = [\"s.sh\"]\n"), &plain, &[], &none).is_err());
        assert!(activation_fault(&m("[target.linux-64.activation.env]\nPYTHONPATH = \"$PIXI_PROJECT_ROOT/src\"\n"), &plain, &[], &none).unwrap_err().contains("activation variable PYTHONPATH"));
        let f = fx("on_activation");
        std::fs::write(f.repo.join("pixi.toml"), "[activation]\nscripts = [\"setup.sh\"]\n").unwrap();
        sh(&f.repo, "git", &["add", "-A"]);
        sh(&f.repo, "git", &["commit", "-qm", "activation"]);
        let at = sh(&f.repo, "git", &["rev-parse", "HEAD"]);
        let e = text(f.prep(&at));
        assert!(e.contains("activation script \"setup.sh\" would be missing there") && e.contains("`env_files`"), "{e}");
    }

    fn argv(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    fn folder_vars(text: &str, words: &[&str]) -> std::result::Result<Vec<String>, String> {
        activation_fault(&manifest(text).unwrap(), &argv(&["pixi.toml", "pixi.lock"]), &argv(words), &|_| Ok(None)).map(|a| a.from_code)
    }

    const ONE_VAR: &str = "[feature.engine.activation.env]\nPYTHONPATH = \"$PIXI_PROJECT_ROOT/code\"\n";

    #[test]
    fn a_variable_the_command_sets_from_the_code_folder_is_let_through() {
        for words in [
            &["-e", "engine", "env", "PYTHONPATH=$JOB_CODE/code", "python", "run.py"][..],
            &["env", "PYTHONPATH=/opt/x:$JOB_CODE/code", "python"],
        ] {
            assert_eq!(folder_vars(ONE_VAR, words), Ok(argv(&["PYTHONPATH"])), "{words:?}");
        }
    }

    #[test]
    fn the_braced_form_of_the_code_folder_counts() {
        assert_eq!(folder_vars(ONE_VAR, &["env", "PYTHONPATH=${JOB_CODE}/code", "python"]), Ok(argv(&["PYTHONPATH"])));
    }

    #[test]
    fn a_variable_set_in_bash_c_text_or_one_word_of_shell_text_counts() {
        for words in [
            &["bash", "-c", "cd x && PYTHONPATH=\"$JOB_CODE/code\" python run.py"][..],
            &["sh", "-c", "export PYTHONPATH=${JOB_CODE}/code; python run.py"],
            &["-e", "engine", "/bin/bash", "-e", "-lc", "true;PYTHONPATH=$JOB_CODE/code python run.py"],
            &["PYTHONPATH=\"$JOB_CODE/code\" python run.py"],
        ] {
            assert_eq!(folder_vars(ONE_VAR, words), Ok(argv(&["PYTHONPATH"])), "{words:?}");
        }
    }

    #[test]
    fn an_uncovered_variable_is_refused_with_the_words_to_put_in_the_command() {
        for words in [
            &["python", "run.py"][..],
            &["env", "PYTHONPATH=/code", "python"],
            &["env", "PYTHONPATH=$JOB_CODEX/code", "python", "$JOB_CODE/a.py"],
            &["env", "MYPYTHONPATH=$JOB_CODE/code", "python"],
            &["echo", "--x=PYTHONPATH=$JOB_CODE"],
            &["bash", "-c", "PYTHONPATH=/a python $JOB_CODE/run.py"],
            &["bash", "-c", "PYTHONPATH='$JOB_CODE/code' python run.py"],
        ] {
            let e = folder_vars(ONE_VAR, words).unwrap_err();
            assert!(e.contains("activation variable PYTHONPATH = \"$PIXI_PROJECT_ROOT/code\""), "{words:?}: {e}");
        }
        let e = folder_vars(ONE_VAR, &["python", "run.py"]).unwrap_err();
        assert!(e.contains("put `env 'PYTHONPATH=$JOB_CODE/code'` just before the program") && e.contains("-e NAME"), "{e}");
        // one word is shell text, where single quotes would keep $JOB_CODE as it is written
        let e = folder_vars(ONE_VAR, &["python run.py"]).unwrap_err();
        assert!(e.contains("put `export PYTHONPATH=\"$JOB_CODE/code\";` before the program in the shell text"), "{e}");
        // a word of its own expands $JOB_CODE and $HOME only: another variable needs shell text
        let e = folder_vars("[activation.env]\nP = \"${PIXI_WORKSPACE_ROOT}/a:$PATH\"\n", &["python", "run.py"]).unwrap_err();
        assert!(e.contains("put `bash -c 'export P=\"$JOB_CODE/a:$PATH\"; PROGRAM ARGS'` in place of the program"), "{e}");
    }

    #[test]
    fn one_uncovered_variable_of_two_refuses_naming_it_alone() {
        let two = "[activation.env]\nA = \"$PIXI_PROJECT_ROOT/a\"\n[feature.g.activation.env]\nB = \"$PIXI_PROJECT_ROOT/b\"\n";
        let e = folder_vars(two, &["env", "A=$JOB_CODE/a", "python"]).unwrap_err();
        assert!(e.contains("activation variable B = ") && e.contains("`env 'B=$JOB_CODE/b'`") && !e.contains("A="), "{e}");
        let e = folder_vars(two, &["python", "run.py"]).unwrap_err();
        assert!(e.contains("`env 'A=$JOB_CODE/a' 'B=$JOB_CODE/b'`"), "{e}");
        assert_eq!(folder_vars(two, &["env", "A=$JOB_CODE/a", "B=$JOB_CODE/b", "python"]), Ok(argv(&["A", "B"])));
    }

    // Linux only: the stand-in ssh runs the scripts of a cluster machine (`nproc`, GNU tools)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_start_let_through_says_which_variable_the_command_sets_once() {
        let f = fx("on_fromcode");
        std::fs::write(f.repo.join("pixi.toml"), format!("{ONE_VAR}[target.linux-64.activation.env]\nPYTHONPATH = \"$PIXI_PROJECT_ROOT/code\"\n")).unwrap();
        sh(&f.repo, "git", &["add", "-A"]);
        sh(&f.repo, "git", &["commit", "-qm", "activation"]);
        sh(&f.repo, "git", &["push", "-q", "origin", "main"]);
        let at = sh(&f.repo, "git", &["rev-parse", "HEAD"]);
        let start = |w: &[&str]| prepare_code(&f.ssh(), &f.machine(), &f.repo, &at, &argv(w), None, &[]);
        let e = text(start(&["python", "run.py"]));
        assert!(e.contains("pixi.toml lies in the environment's folder") && e.contains("`env 'PYTHONPATH=$JOB_CODE/code'`"), "{e}");
        let note = start(&["env", "PYTHONPATH=$JOB_CODE/code", "python", "run.py"]).unwrap().note;
        let line = "PYTHONPATH is set by the command from $JOB_CODE (the manifest's value would point at the environment folder)";
        assert_eq!(note.matches(line).count(), 1, "{note}");
    }

    // how the words reach the machine: $JOB_CODE stays as written on the PC and expands there, and `env` passes the other checks
    // Linux only: the stand-in ssh runs the scripts of a cluster machine (`nproc`, GNU tools)
    #[cfg(target_os = "linux")]
    #[test]
    fn an_env_word_reaches_the_machine_with_the_code_folder_filled_in_there() {
        let words = argv(&["env", "PYTHONPATH=$JOB_CODE/code", "printenv", "PYTHONPATH"]);
        let f = fx("on_envword");
        std::fs::write(f.repo.join("pixi.toml"), "[tasks]\nfit = \"x\"\n").unwrap();
        sh(&f.repo, "git", &["add", "-A"]);
        sh(&f.repo, "git", &["commit", "-qm", "task"]);
        check_words(&f.repo, &sh(&f.repo, "git", &["rev-parse", "HEAD"]), &words).unwrap();
        assert_eq!(crate::run::progcheck::remote_program(&words), Some(Remote::Name { name: "printenv".into(), env: "default".into() }));
        let remote = f.dir.join("remote_home");
        fake_ssh(&f.dir, "remote", &remote);
        let m = Machine { ssh: "remote".into(), ..f.machine() };
        std::fs::create_dir_all(remote.join(".pixi/bin")).unwrap();
        crate::core::exe::write_exe(&remote.join(".pixi/bin/pixi"), "#!/bin/bash\nshift 5\nexec \"$@\"\n", 0o755).unwrap();
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 4, &words, 5, &Asks::default());
        let wrap = format!("ssh() {{ bash {} \"$@\"; }}; {cmd}", f.ssh.display());
        let r = Command::new("bash").arg("-c").arg(wrap).env("JOB_ID", "1220-000000-0001").env("JOB_CODE", "/not/this/pc").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), format!("{}/w/h_abc/code", remote.display()), "{}", String::from_utf8_lossy(&r.stderr));
    }

    #[test]
    fn env_build_and_env_files_are_checked_when_the_machine_list_is_read() {
        let f = fx("on_envkeys");
        for (keys, want) in [
            ("env_build = 3\n", "`env_build` must be shell text"),
            ("env_build = \" \"\n", "`env_build` must be shell text"),
            ("env_files = [\"pixi.toml\", \"../x\"]\n", "must be a plain path inside the repo"),
            ("env_files = [\"a b\"]\n", "must be a plain path inside the repo"),
            ("env_files = [\"/etc\"]\n", "must be a plain path inside the repo"),
        ] {
            std::fs::write(&f.cfg, format!("[node1]\nssh = \"node1\"\nroot = \"~/w\"\n{keys}")).unwrap();
            assert!(text(load_machines(&f.cfg, &banned())).contains(want), "{keys}");
        }
    }

    #[test]
    fn a_command_that_names_a_pixi_task_is_refused_and_a_manifest_that_is_not_toml_too() {
        let f = fx("on_task");
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let commit = |text: &str| {
            std::fs::write(f.repo.join("pixi.toml"), text).unwrap();
            sh(&f.repo, "git", &["add", "-A"]);
            sh(&f.repo, "git", &["commit", "-qm", "manifest"]);
            sh(&f.repo, "git", &["rev-parse", "HEAD"])
        };
        let bad = commit("env one\n");
        assert!(text(check_words(&f.repo, &bad, &words(&["python", "run.py"]))).contains("not valid TOML"));
        assert!(text(f.prep(&bad)).contains("not valid TOML"));
        let at = commit("[tasks]\nfit = \"python run.py\"\n[feature.gpu.tasks]\ntrain = \"python t.py\"\n[target.linux-64.tasks]\ntfit = \"python l.py\"\n");
        for task in ["fit", "train", "tfit"] {
            let e = text(check_words(&f.repo, &at, &words(&[task, "--fast"])));
            assert!(e.contains(&format!("{task:?} is a task of pixi.toml")) && e.contains("$JOB_CODE"), "{e}");
        }
        assert!(text(check_words(&f.repo, &at, &words(&["-e", "gpu", "train"]))).contains("\"train\" is a task"));
        assert!(text(check_words(&f.repo, &at, &words(&["--clean-env", "--environment", "gpu", "fit"]))).contains("\"fit\" is a task"));
        assert!(check_words(&f.repo, &at, &words(&["-e", "gpu", "python", "fit"])).is_ok());
        assert!(check_words(&f.repo, &at, &words(&["python", "fit"])).is_ok());
        assert!(check_words(&f.repo, &at, &words(&["fit; echo shell text of one word runs under bash -c"])).is_ok());
    }

    // Linux only: the stand-in ssh runs the scripts of a cluster machine (`nproc`, GNU tools)
    #[cfg(target_os = "linux")]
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
        crate::core::exe::write_exe(&remote.join(".pixi/bin/pixi"), format!("#!/bin/bash\nexec bash {} \"$@\"\n", pixi.display()), 0o755).unwrap();
        let wrap = format!("ssh() {{ bash {} \"$@\"; }}; ", f.ssh.display());
        let n = std::cell::Cell::new(0);
        // each call is a job of its own, with its own run folder
        let run = |cmd: &str| {
            n.set(n.get() + 1);
            Command::new("bash").arg("-c").arg(format!("{wrap}{cmd}")).env("JOB_ID", format!("1220-000000-{:04}", n.get())).output().unwrap()
        };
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
        let m = Machine { name: "node1".into(), ssh: "node1".into(), root: "~/w".into(), pixi: "~/.pixi/bin/pixi".into(), env_files: vec![], env_build: None, env: vec![("Q".into(), "a$HOME".into())], limits: Limits::default() };
        let got = remote_command(&m, "~/w/h_abc", "proj", 4, &["python".into(), "run.py".into()], 5, &Asks { disk: Some(1 << 40), ..Asks::default() });
        assert_eq!(got, r####"ssh -o BatchMode=yes -o ConnectTimeout=8 -o ControlMaster=no -o ControlPath=none -o ServerAliveInterval=15 -o ServerAliveCountMax=8 node1 "J=$JOB_ID; " 'set -e; [ -n "$J" ] || { echo '"'"'job run --on: no job ID for the run folder'"'"' >&2; exit 125; }; R="$HOME/w"; W="$R/proj"; D="$W/.job/$J"; mkdir -p "$W" && cd "$W" || exit 125; export JOB_CODE="$HOME/w/h_abc"; export OMP_NUM_THREADS=4 MKL_NUM_THREADS=4 OPENBLAS_NUM_THREADS=4 RAYON_NUM_THREADS=4 NUMBA_NUM_THREADS=4 POLARS_MAX_THREADS=4 JOB_THREADS=4 JOB_SETUP_BROKEN_EXIT=78 Q="a$HOME"; echo "### job-link $J reached" >&2; if [ ! -f "$D/pid" ]; then [ -z "${JOB_FOLLOW_ONLY-}" ] || { echo "### job-link $J not-found" >&2; echo "### no run of $J on this machine: nothing was started" >&2; exit 125; }; mkdir -p "$D"; JOB_RUN_ID="$J" setsid nohup bash -c '"'"'nice -n 5 "$HOME/.pixi/bin/pixi" run --frozen --no-install --manifest-path "$JOB_CODE/pixi.toml" python run.py; c=$?; echo $c > "$1/exit.part" && mv "$1/exit.part" "$1/exit"'"'"' job-run "$D" > "$D/log" 2>&1 < /dev/null & echo $! > "$D/pid"; P="$(cat "$D/pid")"; else echo "### following the run already started in $D" >&2; P="$(cat "$D/pid")"; if grep -qsxzF "JOB_RUN_ID=$J" "/proc/$P/environ"; then [ -f "$D/exit" ] || echo "### job-link $J running" >&2; else P=; fi; fi; F=$((${JOB_LOG_FROM:-0}+1)); if [ -n "$P" ]; then tail -c +"$F" -F --pid="$P" "$D/log" 2>/dev/null || true; else tail -c +"$F" "$D/log" || true; fi; c=; [ ! -f "$D/exit" ] || c="$(cat "$D/exit")" || c=; case $c in ""|*[!0-9]*) ;; *) echo "### job-link $J exit $c" >&2; exit "$c" ;; esac; echo "### job-link $J lost" >&2; echo "### the run on this machine ended without writing its exit code ($D/exit is missing, empty or unreadable): it was killed, the machine restarted, or its disk filled" >&2; exit 125'"####);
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

    #[cfg(target_os = "linux")]
    fn fake_bin(dir: &Path, fakes: &[(&str, &str)]) -> PathBuf {
        let bin = dir.join("fakebin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, body) in fakes {
            crate::core::exe::write_exe(&bin.join(name), format!("#!/bin/sh\n{body}\n"), 0o755).unwrap();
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
        assert_eq!(code, Some(125), "{out}");
        assert!(out.contains("20.0 GB free") && out.contains("min_free_gb = 50 GB") && !out.contains("ran\n"), "{out}");
        let l10 = Limits { min_free_gb: Some(10.0), ..Limits::default() };
        let (code, out, _) = run_limited("df_disk", l10.clone(), vec![], Asks { disk: Some(30 << 30), ..Asks::default() }, &df, "echo ran");
        assert_eq!(code, Some(125), "{out}");
        assert!(out.contains("20.0 GB free") && out.contains("--disk 30.0 GB"), "{out}");
        let (code, out, _) = run_limited("df_ok", l10, vec![], Asks::default(), &df, "echo ran");
        assert!(code == Some(0) && out.contains("ran"), "{out}");
        let (code, out, _) = run_limited("df_bad", l, vec![], Asks::default(), &[("df", "exit 1")], "echo ran");
        assert!(code == Some(125) && out.contains("cannot read the free space") && !out.contains("ran\n"), "{out}");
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
        let (code, out, _) = run_limited("pick_full", l.clone(), vec![], asks(), &[("nvidia-smi", &smi(100))], "echo ran");
        assert_eq!(code, Some(125), "{out}");
        // the record's own command texts (the remote script and the user's words) must not swallow the refusal line
        let m = Machine { limits: l, ..fx("pick_record").machine() };
        let sent = remote_command(&m, "~/w/h_abc", "proj", 2, &["echo ran".into()], 5, &asks());
        let why = crate::run::reason::failure_reason(&out, 160, "12.0 GB", &[&sent, "echo ran"]).0;
        assert!(why.contains("no free GPU") && why.contains("GPU 0: only 100 MiB free"), "{why}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_command_on_a_machine_gets_the_setup_broken_code() {
        // 78 is sysexits' EX_CONFIG
        let (code, out, _) = run_limited("setup_code", Limits::default(), vec![], Asks::default(), &[], "exit $JOB_SETUP_BROKEN_EXIT");
        assert_eq!(code, Some(78), "{out}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_stopped_run_removes_its_scratch_folder() {
        let (f, m, remote, run) = detached_fx("on_scratch_stop");
        let m = Machine { limits: Limits { local_scratch: true, ..Limits::default() }, ..m };
        let id = format!("1225-{}-stop", std::process::id());
        let dir = PathBuf::from(format!("/tmp/{}-job-{id}", sh(Path::new("/"), "id", &["-un"])));
        let cmd = remote_command(&m, "~/w/h_abc", "proj", 2, &["echo up; sleep 30".into()], 5, &Asks::default());
        let _ = run(&dropped_link(&cmd, &remote.join("w/proj/.job").join(&id)), &id);
        assert!(dir.is_dir(), "{} while the run goes", dir.display());
        assert!(matches!(stop_remote(&f.ssh(), &m, "proj", &id), RemoteStop::Ended { .. }));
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
            let e = fetch_if_done(&f.ssh(), &["rsync"], (&f.cfg, &[], SshAlive::default()), &rec, s, Some("n".into()), &mut log).unwrap();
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
        let e = fetch_if_done(&f.ssh(), &["rsync"], (&f.cfg, &[], SshAlive::default()), &rec, "done", None, &mut log).unwrap();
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
        let e = fetch_if_done(&f.ssh(), &["bash", fake_rsync.to_str().unwrap()], (&f.cfg, &[], SshAlive::default()), &rec, "done", None, &mut Vec::new()).unwrap();
        assert_eq!(e.state, "failed");
        let note = e.note.unwrap();
        assert!(note.contains("fetch from node1 failed: fetch of \"a*.json\" from node1 failed (rsync exit 23)"), "{note}");
    }
}
