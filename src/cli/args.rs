//! Command-line parsing with Python argparse's behaviour for the options `job` has: long options by unique prefix, `--opt=value`,
//! short options, a remainder command after `run`, usage errors with exit code 2.

use super::help;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Flag,
    Value,
    Int,
    Append,
}

#[derive(Clone, Copy)]
pub struct Opt {
    pub names: &'static [&'static str],
    pub dest: &'static str,
    pub kind: Kind,
    /// Mutually exclusive group number (0 = none).
    pub group: u8,
}

const fn o(names: &'static [&'static str], dest: &'static str, kind: Kind) -> Opt {
    Opt { names, dest, kind, group: 0 }
}

const fn g(names: &'static [&'static str], dest: &'static str, kind: Kind, group: u8) -> Opt {
    Opt { names, dest, kind, group }
}

pub struct Spec {
    pub cmd: &'static str,
    pub opts: &'static [Opt],
    /// Positional names in order.
    pub pos: &'static [&'static str],
    /// How many of `pos` may be left out (the last ones).
    pub optional_pos: usize,
    /// The last positional takes everything from the first non-option word (argparse.REMAINDER).
    pub remainder: bool,
}

const HELP: Opt = o(&["-h", "--help"], "help", Kind::Flag);

pub static STEP_ADD: Spec = Spec {
    cmd: "step add",
    opts: &[
        HELP,
        o(&["--id"], "id", Kind::Value),
        o(&["--parent"], "parent", Kind::Value),
        o(&["--state"], "state", Kind::Value),
        o(&["--short"], "short", Kind::Value),
        o(&["--title"], "title", Kind::Value),
        o(&["--question"], "question", Kind::Value),
        o(&["--result"], "result", Kind::Value),
        o(&["--tried"], "tried", Kind::Value),
        o(&["--found"], "found", Kind::Value),
        o(&["--plan"], "plan", Kind::Value),
        o(&["--decides"], "decides", Kind::Value),
        o(&["--reaches-others"], "reaches_others", Kind::Flag),
        o(&["--in-repo"], "in_repo", Kind::Flag),
        o(&["--wait"], "wait", Kind::Value),
        o(&["--option"], "option", Kind::Append),
        o(&["--fig"], "fig", Kind::Append),
        o(&["--caption"], "caption", Kind::Append),
        o(&["--run"], "run", Kind::Append),
        o(&["--run-note"], "run_note", Kind::Append),
        o(&["--file"], "file", Kind::Append),
        o(&["--commit"], "commit", Kind::Append),
        o(&["--note"], "note", Kind::Value),
        o(&["--date"], "date", Kind::Value),
        o(&["--after"], "after", Kind::Append),
        o(&["--revises"], "revises", Kind::Append),
        o(&["--project"], "project", Kind::Value),
        o(&["--dry-run"], "dry_run", Kind::Flag),
    ],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};

pub static STEP_SET: Spec = Spec {
    cmd: "step set",
    opts: &[
        HELP,
        o(&["--parent"], "parent", Kind::Value),
        o(&["--state"], "state", Kind::Value),
        o(&["--short"], "short", Kind::Value),
        o(&["--title"], "title", Kind::Value),
        o(&["--question"], "question", Kind::Value),
        o(&["--result"], "result", Kind::Value),
        o(&["--tried"], "tried", Kind::Value),
        o(&["--found"], "found", Kind::Value),
        o(&["--plan"], "plan", Kind::Value),
        o(&["--decides"], "decides", Kind::Value),
        o(&["--reaches-others"], "reaches_others", Kind::Flag),
        o(&["--in-repo"], "in_repo", Kind::Flag),
        o(&["--wait"], "wait", Kind::Value),
        o(&["--option"], "option", Kind::Append),
        o(&["--fig"], "fig", Kind::Append),
        o(&["--caption"], "caption", Kind::Append),
        o(&["--run"], "run", Kind::Append),
        o(&["--run-note"], "run_note", Kind::Append),
        o(&["--file"], "file", Kind::Append),
        o(&["--commit"], "commit", Kind::Append),
        o(&["--note"], "note", Kind::Value),
        o(&["--date"], "date", Kind::Value),
        o(&["--after"], "after", Kind::Append),
        o(&["--revises"], "revises", Kind::Append),
        o(&["--project"], "project", Kind::Value),
        o(&["--clear-after"], "clear_after", Kind::Flag),
        o(&["--clear-revises"], "clear_revises", Kind::Flag),
        o(&["--clear-wait"], "clear_wait", Kind::Flag),
        o(&["--clear-reply"], "clear_reply", Kind::Flag),
        o(&["--aside-until"], "aside_until", Kind::Value),
        o(&["--aside-when"], "aside_when", Kind::Value),
        o(&["--watch"], "watch", Kind::Value),
        o(&["--aside-back"], "aside_back", Kind::Value),
        o(&["--dry-run"], "dry_run", Kind::Flag),
    ],
    pos: &["id"],
    optional_pos: 0,
    remainder: false,
};

pub static STEP_LIST: Spec = Spec {
    cmd: "step list",
    opts: &[
        HELP,
        o(&["--planned"], "planned", Kind::Flag),
        o(&["--waiting"], "waiting", Kind::Flag),
        o(&["--answered"], "answered", Kind::Flag),
        o(&["--ready"], "ready", Kind::Flag),
        o(&["--all"], "all", Kind::Flag),
        o(&["--json"], "json", Kind::Flag),
        o(&["--project"], "project", Kind::Value),
    ],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};

pub static STEP_SHOW: Spec = Spec {
    cmd: "step show",
    opts: &[
        HELP,
        o(&["--json"], "json", Kind::Flag),
        o(&["--project"], "project", Kind::Value),
    ],
    pos: &["id"],
    optional_pos: 0,
    remainder: false,
};

pub static STEP_SOURCES: Spec = Spec {
    cmd: "step sources",
    opts: &[
        HELP,
        o(&["--json"], "json", Kind::Flag),
        o(&["--project"], "project", Kind::Value),
    ],
    pos: &["id"],
    optional_pos: 0,
    remainder: false,
};

pub static WAIT_ITEM_ADD: Spec = Spec {
    cmd: "wait-item add",
    opts: &[
        HELP,
        o(&["--kind"], "kind", Kind::Value),
        o(&["--title"], "title", Kind::Value),
        o(&["--url"], "url", Kind::Value),
        o(&["--file"], "file", Kind::Value),
        o(&["--reaches-others"], "reaches_others", Kind::Flag),
        o(&["--id"], "id", Kind::Value),
        o(&["--project"], "project", Kind::Value),
    ],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};

pub static WAIT_ITEM_DONE: Spec = Spec { cmd: "wait-item done", opts: &[HELP, o(&["--project"], "project", Kind::Value)], pos: &["id"], optional_pos: 0, remainder: false };

pub static WAIT_ITEM_SET: Spec = Spec {
    cmd: "wait-item set",
    opts: &[
        HELP,
        o(&["--aside-until"], "aside_until", Kind::Value),
        o(&["--aside-when"], "aside_when", Kind::Value),
        o(&["--watch"], "watch", Kind::Value),
        o(&["--aside-back"], "aside_back", Kind::Value),
        o(&["--project"], "project", Kind::Value),
    ],
    pos: &["id"],
    optional_pos: 0,
    remainder: false,
};

const PERSON_FIELDS: [Opt; 4] = [o(&["--place"], "place", Kind::Value), o(&["--also"], "also", Kind::Value), o(&["--line"], "line", Kind::Value), o(&["--through"], "through", Kind::Value)];

pub static PERSON_ADD: Spec = Spec { cmd: "person add", opts: &[HELP, PERSON_FIELDS[0], PERSON_FIELDS[1], PERSON_FIELDS[2], PERSON_FIELDS[3]], pos: &["name"], optional_pos: 0, remainder: false };

pub static PERSON_SET: Spec = Spec { cmd: "person set", opts: &[HELP, o(&["--name"], "name", Kind::Value), PERSON_FIELDS[0], PERSON_FIELDS[1], PERSON_FIELDS[2], PERSON_FIELDS[3]], pos: &["name"], optional_pos: 0, remainder: false };

pub static PERSON_NOTE: Spec = Spec { cmd: "person note", opts: &[HELP], pos: &["name", "text"], optional_pos: 0, remainder: false };

pub static PERSON_ITEM: Spec = Spec {
    cmd: "person add-item",
    opts: &[
        HELP,
        o(&["--title"], "title", Kind::Value),
        o(&["--text"], "text", Kind::Value),
        o(&["--project"], "project", Kind::Value),
        o(&["--link"], "link", Kind::Value),
        o(&["--link-label"], "link_label", Kind::Value),
        o(&["--date"], "date", Kind::Value),
    ],
    pos: &["name"],
    optional_pos: 0,
    remainder: false,
};

pub static PERSON_LIST: Spec = Spec { cmd: "person list", opts: &[HELP, o(&["--json"], "json", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };

pub static PERSON_SHOW: Spec = Spec { cmd: "person show", opts: &[HELP, o(&["--json"], "json", Kind::Flag)], pos: &["name"], optional_pos: 0, remainder: false };

pub static PERSON_YOU: Spec = Spec { cmd: "person you", opts: &[HELP, o(&["--line"], "line", Kind::Value)], pos: &["name"], optional_pos: 0, remainder: false };

pub static RUN: Spec = Spec {
    cmd: "run",
    opts: &[
        HELP,
        o(&["--why"], "why", Kind::Value),
        o(&["--step"], "step", Kind::Value),
        o(&["--by"], "by", Kind::Value),
        o(&["--name"], "name", Kind::Value),
        o(&["--project"], "project", Kind::Value),
        o(&["--cwd"], "cwd", Kind::Value),
        o(&["--gpu"], "gpu", Kind::Flag),
        o(&["--gpu-mem"], "gpu_mem", Kind::Value),
        o(&["--on"], "on", Kind::Value),
        o(&["--code"], "code", Kind::Value),
        o(&["--fetch"], "fetch", Kind::Append),
        o(&["--fetch-to"], "fetch_to", Kind::Value),
        o(&["--share"], "share", Kind::Flag),
        o(&["--slot"], "slot", Kind::Append),
        o(&["--eta"], "eta", Kind::Value),
        o(&["--review"], "review", Kind::Value),
        o(&["--threads"], "threads", Kind::Int),
        o(&["--after"], "after", Kind::Append),
        o(&["--hold"], "hold", Kind::Flag),
        o(&["--desk"], "desk", Kind::Flag),
        o(&["--does"], "does", Kind::Value),
        o(&["--risk"], "risk", Kind::Value),
        o(&["--auto-ok"], "auto_ok", Kind::Flag),
        o(&["--needs-ok"], "needs_ok", Kind::Flag),
        o(&["--out"], "out", Kind::Value),
        o(&["--disk"], "disk", Kind::Value),
        o(&["--mem"], "mem", Kind::Value),
        o(&["--force-mem"], "force_mem", Kind::Flag),
        o(&["--force-disk"], "force_disk", Kind::Flag),
        o(&["--queue"], "queue", Kind::Flag),
        o(&["--check"], "check", Kind::Flag),
        o(&["--expect-fail"], "expect_fail", Kind::Flag),
        o(&["--score"], "score", Kind::Flag),
        o(&["--sealed"], "sealed", Kind::Append),
        o(&["--sealed-make"], "sealed_make", Kind::Append),
        o(&["--here"], "here", Kind::Flag),
        o(&["--timing"], "timing", Kind::Flag),
        o(&["--allow-sealed-readable"], "allow_sealed_readable", Kind::Flag),
        o(&["--nice"], "nice", Kind::Int),
        o(&["--retry"], "retry", Kind::Flag),
        o(&["--options-json"], "options_json", Kind::Flag),
        g(&["--follow", "-f"], "follow", Kind::Flag, 1),
        g(&["--wait"], "wait", Kind::Flag, 1),
    ],
    pos: &["cmd"],
    optional_pos: 1,
    remainder: true,
};

pub static SEALED_STATUS: Spec = Spec { cmd: "sealed status", opts: &[HELP], pos: &["dir"], optional_pos: 0, remainder: false };

pub static SEALED_GENERATED: Spec = Spec { cmd: "sealed generated", opts: &[HELP, o(&["--job"], "job", Kind::Value)], pos: &["dir"], optional_pos: 0, remainder: false };

pub static LS: Spec = Spec {
    cmd: "ls",
    opts: &[
        HELP,
        o(&["-a", "--all"], "all", Kind::Flag),
        o(&["--since"], "since", Kind::Value),
        o(&["--by"], "by", Kind::Value),
        o(&["--project"], "project", Kind::Value),
        o(&["--json"], "json", Kind::Flag),
    ],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};

pub static WAIT: Spec = Spec { cmd: "wait", opts: &[HELP, o(&["--through-stall"], "through_stall", Kind::Flag), o(&["--fail-fast"], "fail_fast", Kind::Flag)], pos: &["id"], optional_pos: 0, remainder: false };

pub static LOGS: Spec =
    Spec { cmd: "logs", opts: &[HELP, o(&["-f", "--follow"], "follow", Kind::Flag), o(&["-n"], "n", Kind::Int)], pos: &["id"], optional_pos: 0, remainder: false };

pub static STOP: Spec = Spec { cmd: "stop", opts: &[HELP, o(&["--force"], "force", Kind::Flag)], pos: &["id"], optional_pos: 0, remainder: false };
pub static PAUSE: Spec = Spec { cmd: "pause", opts: &[HELP, o(&["--force"], "force", Kind::Flag)], pos: &["id"], optional_pos: 0, remainder: false };
pub static RESUME: Spec = Spec { cmd: "resume", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static MEM: Spec = Spec { cmd: "mem", opts: &[HELP, o(&["--force-mem"], "force_mem", Kind::Flag), o(&["--force"], "force", Kind::Flag), o(&["--by"], "by", Kind::Value)], pos: &["id", "size"], optional_pos: 0, remainder: false };
pub static SHOW: Spec = Spec { cmd: "show", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static HOLD_OK: Spec = Spec { cmd: "hold-ok", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static NEEDS_OK: Spec = Spec { cmd: "needs-ok", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static AGAIN: Spec = Spec { cmd: "again", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static REATTACH: Spec = Spec { cmd: "reattach", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static START: Spec = Spec { cmd: "start", opts: &[HELP, o(&["--force-mem"], "force_mem", Kind::Flag), o(&["--force-disk"], "force_disk", Kind::Flag)], pos: &["id"], optional_pos: 0, remainder: false };
pub static REPOINT: Spec = Spec {
    cmd: "repoint",
    opts: &[HELP, o(&["--after"], "after", Kind::Append), o(&["--none"], "none", Kind::Flag), o(&["--force"], "force", Kind::Flag)],
    pos: &["id"],
    optional_pos: 0,
    remainder: false,
};
pub static TOP: Spec = Spec { cmd: "top", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
pub static JSON: Spec = Spec { cmd: "json", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
pub static PRUNE: Spec = Spec { cmd: "prune", opts: &[HELP], pos: &["days"], optional_pos: 1, remainder: false };
pub static AUTO_HELD: Spec = Spec { cmd: "auto-held", opts: &[HELP], pos: &["mode"], optional_pos: 1, remainder: false };
/// `--shadow` is left out of the help text on purpose: the help is Python's, byte for byte (compat/cli).
pub static SERVE: Spec = Spec { cmd: "serve", opts: &[HELP, o(&["--host"], "host", Kind::Value), o(&["--port"], "port", Kind::Int), o(&["--shadow"], "shadow", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static DU: Spec = Spec { cmd: "du", opts: &[HELP, o(&["-n"], "n", Kind::Int)], pos: &[], optional_pos: 0, remainder: false };
pub static MEMGUARD: Spec = Spec { cmd: "memguard", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
pub static INSTALL: Spec = Spec {
    cmd: "install",
    opts: &[HELP, o(&["-y", "--yes"], "yes", Kind::Flag), o(&["--ask"], "ask", Kind::Flag), o(&["--no-claude"], "no_claude", Kind::Flag), o(&["--dry-run"], "dry_run", Kind::Flag), o(&["--kind"], "kind", Kind::Value), o(&["--no-open"], "no_open", Kind::Flag)],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};
pub static UNINSTALL: Spec = Spec { cmd: "uninstall", opts: &[HELP, o(&["--dry-run"], "dry_run", Kind::Flag), o(&["--purge"], "purge", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static WHO: Spec = Spec {
    cmd: "who",
    opts: &[HELP, o(&["--roster"], "roster", Kind::Value), o(&["--json"], "json", Kind::Flag), o(&["--objectives"], "objectives", Kind::Flag)],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};
pub static AGENT: Spec = Spec {
    cmd: "agent",
    opts: &[HELP, o(&["--endpoint"], "endpoint", Kind::Value), o(&["--model"], "model", Kind::Value), o(&["--name"], "name", Kind::Value), o(&["--cwd"], "cwd", Kind::Value),
            o(&["--once"], "once", Kind::Flag), o(&["--max-steps"], "max_steps", Kind::Int)],
    pos: &["task"],
    optional_pos: 0,
    remainder: true,
};
pub static TELL: Spec = Spec {
    cmd: "tell",
    opts: &[HELP, o(&["--no-wait"], "no_wait", Kind::Flag), o(&["--also"], "also", Kind::Append)],
    pos: &["name", "text"],
    optional_pos: 0,
    remainder: false,
};
pub static TESTPROOF: Spec = Spec {
    cmd: "testproof",
    opts: &[HELP, o(&["--repo"], "repo", Kind::Value), o(&["--cmd"], "cmd", Kind::Value), o(&["--json"], "json", Kind::Flag)],
    pos: &["commit"],
    optional_pos: 0,
    remainder: false,
};
pub static MCP: Spec = Spec { cmd: "mcp", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
/// `job session propose`: the required options are checked by the command (the parser has no "required" mark); the two prompt options
/// exclude each other.
pub static SESSION_PROPOSE: Spec = Spec {
    cmd: "session propose",
    opts: &[
        HELP,
        o(&["--title"], "title", Kind::Value),
        o(&["--place"], "place", Kind::Value),
        o(&["--dir"], "dir", Kind::Value),
        o(&["--model"], "model", Kind::Value),
        o(&["--mode"], "mode", Kind::Value),
        o(&["--why"], "why", Kind::Value),
        o(&["--by"], "by", Kind::Value),
        g(&["--prompt"], "prompt", Kind::Value, 1),
        g(&["--prompt-file"], "prompt_file", Kind::Value, 1),
    ],
    pos: &[],
    optional_pos: 0,
    remainder: false,
};
pub static COMMAND_PROPOSE: Spec = Spec {
    cmd: "command propose",
    opts: &[
        HELP,
        o(&["--title"], "title", Kind::Value),
        o(&["--why"], "why", Kind::Value),
        o(&["--back"], "back", Kind::Value),
        o(&["--risk"], "risk", Kind::Value),
        o(&["--when"], "when", Kind::Value),
        o(&["--paste"], "paste", Kind::Flag),
        o(&["--where"], "where", Kind::Value),
        o(&["--dir"], "dir", Kind::Value),
        o(&["--by"], "by", Kind::Value),
    ],
    pos: &["command"],
    optional_pos: 0,
    remainder: true,
};
pub static COMMAND_LS: Spec = Spec { cmd: "command ls", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
pub static COMMAND_DISMISS: Spec = Spec { cmd: "command dismiss", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static SESSION_LS: Spec = Spec { cmd: "session ls", opts: &[HELP], pos: &[], optional_pos: 0, remainder: false };
pub static SESSION_DISMISS: Spec = Spec { cmd: "session dismiss", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };
pub static USE: Spec = Spec { cmd: "use", opts: &[HELP, o(&["--fork"], "fork", Kind::Value), o(&["--no-restart"], "no_restart", Kind::Flag)], pos: &["tag"], optional_pos: 0, remainder: false };
pub static UPDATE: Spec = Spec { cmd: "update", opts: &[HELP, o(&["--no-restart"], "no_restart", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static VERSION: Spec = Spec { cmd: "version", opts: &[HELP], pos: &["words"], optional_pos: 1, remainder: true };
pub static FEATURES: Spec = Spec { cmd: "features", opts: &[HELP, o(&["--days"], "days", Kind::Int), o(&["--json"], "json", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static MEM_LOG: Spec = Spec { cmd: "mem-log", opts: &[HELP, o(&["--days"], "days", Kind::Int), o(&["--json"], "json", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static PERF_PROBE: Spec = Spec { cmd: "perf-probe", opts: &[HELP, o(&["--days"], "days", Kind::Int), o(&["--json"], "json", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static RESTART: Spec = Spec { cmd: "_restart", opts: &[HELP, o(&["--verify"], "verify", Kind::Flag)], pos: &[], optional_pos: 0, remainder: false };
pub static EXEC: Spec = Spec { cmd: "_exec", opts: &[HELP], pos: &["id"], optional_pos: 0, remainder: false };

/// One spelling of an option, as `job run --options-json` prints it for a program that reads command lines.
#[derive(Debug, serde::Serialize)]
pub struct OptionRow {
    pub name: &'static str,
    pub takes_value: bool,
    /// Each use adds a value; of any other option the last use wins.
    pub repeatable: bool,
}

/// Every spelling of every option of `spec`, from the table the parser reads.
pub fn option_rows(spec: &Spec) -> Vec<OptionRow> {
    spec.opts
        .iter()
        .flat_map(|op| {
            let (takes_value, repeatable) = match op.kind {
                Kind::Flag => (false, false),
                Kind::Value | Kind::Int => (true, false),
                Kind::Append => (true, true),
            };
            op.names.iter().map(move |&name| OptionRow { name, takes_value, repeatable })
        })
        .collect()
}

/// The commands of this stage with their specs. `list` is an alias of `ls`.
pub fn spec_of(cmd: &str) -> Option<&'static Spec> {
    Some(match cmd {
        "run" => &RUN,
        "ls" | "list" => &LS,
        "wait" => &WAIT,
        "logs" => &LOGS,
        "stop" => &STOP,
        "pause" => &PAUSE,
        "resume" => &RESUME,
        "mem" => &MEM,
        "show" => &SHOW,
        "hold-ok" => &HOLD_OK,
        "needs-ok" => &NEEDS_OK,
        "again" => &AGAIN,
        "reattach" => &REATTACH,
        "start" => &START,
        "repoint" => &REPOINT,
        "top" => &TOP,
        "json" => &JSON,
        "prune" => &PRUNE,
        "auto-held" => &AUTO_HELD,
        "serve" => &SERVE,
        "memguard" => &MEMGUARD,
        "install" => &INSTALL,
        "uninstall" => &UNINSTALL,
        "who" => &WHO,
        "agent" => &AGENT,
        "tell" => &TELL,
        "testproof" => &TESTPROOF,
        "mcp" => &MCP,
        "du" => &DU,
        "features" => &FEATURES,
        "perf-probe" => &PERF_PROBE,
        "mem-log" => &MEM_LOG,
        "use" => &USE,
        "update" => &UPDATE,
        "version" => &VERSION,
        "_restart" => &RESTART,
        "_exec" => &EXEC,
        _ => return None,
    })
}

/// Commands the Python tool has that this stage does not build (they fail loudly, they are not unknown).
pub const NOT_BUILT: &[&str] = &["connector", "upstream", "approval", "workflows", "plan", "page", "nudge", "watchdog", "backup"];

/// The names the top-level usage lists.
pub const CHOICES: &[&str] = &[
    "run", "_exec", "ls", "list", "top", "start", "hold-ok", "needs-ok", "auto-held", "repoint", "again", "reattach", "show", "stop", "pause", "resume", "mem", "wait", "logs", "json", "du", "serve",
    "use", "update", "version", "mcp", "connector", "who", "upstream", "approval", "workflows", "plan", "page", "nudge", "memguard", "watchdog", "backup", "prune", "loop", "away", "agent", "tell", "testproof", "features", "perf-probe", "mem-log",
];

/// Whether the commands in [`NOT_BUILT`] are listed: only where `python_cli` is configured, since elsewhere they cannot run.
/// A config that cannot be read stops the program with the cause (no list is guessed).
pub fn show_unbuilt() -> bool {
    static SHOW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SHOW.get_or_init(|| match crate::core::config::Config::load() {
        Ok(c) => c.python_cli.is_some(),
        Err(e) => {
            eprintln!("job: {e}");
            crate::core::fallback::flush();
            std::process::exit(1);
        }
    })
}

/// [`CHOICES`] without the commands of [`NOT_BUILT`] when `python_cli` is not set.
pub fn choices() -> Vec<&'static str> {
    let show = show_unbuilt();
    CHOICES.iter().copied().filter(|c| show || !NOT_BUILT.contains(c)).collect()
}

#[derive(Debug, Default)]
pub struct Parsed {
    flags: HashMap<&'static str, bool>,
    vals: HashMap<&'static str, Vec<String>>,
    pub pos: Vec<String>,
}

impl Parsed {
    pub fn flag(&self, dest: &str) -> bool {
        // fallback: a flag that was not given is false
        self.flags.get(dest).copied().unwrap_or(false)
    }
    /// True when the flag `dest` is all the command line holds.
    pub fn only_flag(&self, dest: &str) -> bool {
        self.flag(dest) && self.flags.len() == 1 && self.vals.is_empty() && self.pos.is_empty()
    }
    pub fn val(&self, dest: &str) -> Option<&str> {
        self.vals.get(dest).and_then(|v| v.last()).map(String::as_str)
    }
    pub fn all(&self, dest: &str) -> Vec<String> {
        // fallback: an option that was not given is empty
        self.vals.get(dest).cloned().unwrap_or_default()
    }
    pub fn int(&self, dest: &str) -> Option<i64> {
        self.val(dest).map(|v| v.trim().parse().expect("validated at parse time"))
    }
    pub fn id(&self) -> &str {
        &self.pos[0]
    }
}

/// What the command line asks the program to do instead of running a command.
pub enum Stop {
    /// Print to stdout, exit 0.
    Help(String),
    /// Print to stderr, exit 2 (a usage error).
    Usage(String),
}

fn usage_of(cmd: &str) -> String {
    let text = help::help(cmd).expect("every spec has a help text");
    // fallback: a split always yields a first piece; the default is never used
    text.split("\n\n").next().unwrap_or(text).to_string()
}

pub fn top_usage() -> String {
    let choices = choices().join(",");
    format!("usage: job [-h]\n           {{{choices}}} ...")
}

fn sub_error(spec: &Spec, msg: &str) -> Stop {
    Stop::Usage(format!("{}\njob {}: error: {msg}\n", usage_of(spec.cmd), spec.cmd))
}

/// Parse a command's arguments (everything after the command word).
pub fn parse(spec: &'static Spec, args: &[String], threads_default: u32) -> Result<Parsed, Stop> {
    let mut args: Vec<String> = args.to_vec();
    let mut p = Parsed::default();
    let mut unrecognized: Vec<String> = Vec::new();
    let mut i = 0;
    let mut rest_pos: Vec<String> = Vec::new();
    let find_long = |name: &str| -> Result<Option<&'static Opt>, Stop> {
        if let Some(op) = spec.opts.iter().find(|op| op.names.contains(&name)) {
            return Ok(Some(op));
        }
        let hits: Vec<&'static Opt> = spec.opts.iter().filter(|op| op.names.iter().any(|n| n.starts_with("--") && n.starts_with(name))).collect();
        match hits.len() {
            0 => Ok(None),
            1 => Ok(Some(hits[0])),
            _ => {
                let names: Vec<&str> = hits.iter().flat_map(|h| h.names.iter().copied().filter(|n| n.starts_with(name))).collect();
                Err(sub_error(spec, &format!("ambiguous option: {name} could match {}", names.join(", "))))
            }
        }
    };
    let shown = |op: &Opt| op.names.join("/");
    let mut group_seen: HashMap<u8, &'static Opt> = HashMap::new();
    macro_rules! mark {
        ($op:expr) => {{
            if $op.group != 0 {
                if let Some(prev) = group_seen.get(&$op.group) {
                    if prev.dest != $op.dest {
                        return Err(sub_error(spec, &format!("argument {}: not allowed with argument {}", shown($op), shown(prev))));
                    }
                }
                group_seen.insert($op.group, $op);
            }
        }};
    }
    while i < args.len() {
        let a = args[i].clone();
        let a = &a;
        i += 1;
        if a == "--" {
            rest_pos.extend(args[i..].iter().cloned());
            if spec.remainder {
                // argparse keeps the `--` in the remainder; the caller strips it. Keep it out here.
            }
            break;
        }
        let is_opt = a.starts_with('-') && a.len() > 1 && !(a[1..].chars().all(|c| c.is_ascii_digit() || c == '.'));
        if !is_opt {
            if spec.remainder {
                rest_pos.push(a.clone());
                rest_pos.extend(args[i..].iter().cloned());
                break;
            }
            rest_pos.push(a.clone());
            continue;
        }
        // an option
        let (name, inline): (String, Option<String>) = if let Some(long) = a.strip_prefix("--") {
            match long.split_once('=') {
                Some((n, v)) => (format!("--{n}"), Some(v.to_string())),
                None => (a.clone(), None),
            }
        } else {
            let first = &a[..2.min(a.len())];
            let tail = &a[first.len()..];
            (first.to_string(), (!tail.is_empty()).then(|| tail.trim_start_matches('=').to_string()))
        };
        let op = if name.starts_with("--") { find_long(&name)? } else { spec.opts.iter().find(|op| op.names.contains(&name.as_str())) };
        let Some(op) = op else {
            unrecognized.push(a.clone());
            continue;
        };
        match op.kind {
            Kind::Flag => {
                if op.dest == "help" {
                    return Err(Stop::Help(help::help(spec.cmd).expect("help text").replace("{THREADS}", &threads_default.to_string())));
                }
                if let (true, Some(v)) = (name.starts_with("--"), &inline) {
                    return Err(sub_error(spec, &format!("argument {}: ignored explicit argument {v:?}", shown(op))));
                }
                mark!(op);
                p.flags.insert(op.dest, true);
                // a short cluster such as `-fn5`: the rest of the word is another short option
                if !name.starts_with("--") {
                    if let Some(tail) = &inline {
                        args.insert(i, format!("-{tail}"));
                    }
                }
            }
            Kind::Value | Kind::Int | Kind::Append => {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        let next = args.get(i).filter(|n| !(n.starts_with('-') && n.len() > 1 && !n[1..].chars().all(|c| c.is_ascii_digit() || c == '.')));
                        match next {
                            Some(n) => {
                                i += 1;
                                n.clone()
                            }
                            None => return Err(sub_error(spec, &format!("argument {}: expected one argument", shown(op)))),
                        }
                    }
                };
                if op.kind == Kind::Int && v.trim().parse::<i64>().is_err() { // fallback: an int that does not parse is refused with an error right here
                    return Err(sub_error(spec, &format!("argument {}: invalid int value: {v:?}", shown(op)).replace('"', "'")));
                }
                mark!(op);
                let slot = p.vals.entry(op.dest).or_default();
                if op.kind == Kind::Append {
                    slot.push(v);
                } else {
                    *slot = vec![v];
                }
            }
        }
    }
    p.pos.extend(rest_pos);
    finish(spec, p, unrecognized)
}

fn finish(spec: &'static Spec, mut p: Parsed, mut unrecognized: Vec<String>) -> Result<Parsed, Stop> {
    let need = spec.pos.len() - spec.optional_pos;
    if p.pos.len() < need {
        let missing: Vec<&str> = spec.pos[p.pos.len()..need].to_vec();
        return Err(sub_error(spec, &format!("the following arguments are required: {}", missing.join(", "))));
    }
    // `job wait ID [ID ...]` and `job tell NAME TEXT...`: the last positional takes several words
    if !spec.remainder && !matches!(spec.cmd, "wait" | "tell") && p.pos.len() > spec.pos.len() {
        unrecognized.extend(p.pos.split_off(spec.pos.len()));
    }
    if spec.cmd == "auto-held" {
        if let Some(m) = p.pos.first() {
            if !["on", "off", "status"].contains(&m.as_str()) {
                return Err(sub_error(spec, &format!("argument mode: invalid choice: '{m}' (choose from 'on', 'off', 'status')")));
            }
        }
    }
    if spec.cmd == "prune" {
        if let Some(d) = p.pos.first() {
            if d.trim().parse::<i64>().is_err() { // fallback: an int that does not parse is refused with an error right here
                return Err(sub_error(spec, &format!("argument days: invalid int value: '{d}'")));
            }
        }
    }
    if !unrecognized.is_empty() {
        return Err(Stop::Usage(format!("{}\njob: error: unrecognized arguments: {}\n", top_usage(), unrecognized.join(" "))));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_takes_several_ids_and_fail_fast_anywhere() {
        let Ok(p) = parse(&WAIT, &s(&["a1", "--fail-fast", "b2", "c3"]), 22) else { panic!("wait refused several ids") };
        assert_eq!(p.pos, s(&["a1", "b2", "c3"]));
        assert!(p.flag("fail_fast"));
        assert!(parse(&STOP, &s(&["a1", "b2"]), 22).is_err());   // other commands still take one id
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn ok(spec: &'static Spec, v: &[&str]) -> Parsed {
        parse(spec, &s(v), 22).unwrap_or_else(|e| panic!("{}", match e { Stop::Help(t) | Stop::Usage(t) => t }))
    }

    fn err(spec: &'static Spec, v: &[&str]) -> String {
        match parse(spec, &s(v), 22) {
            Err(Stop::Usage(t)) => t,
            Err(Stop::Help(t)) => t,
            Ok(_) => panic!("parsed"),
        }
    }

    #[test]
    fn every_option_of_the_run_parser_is_in_its_option_rows() {
        let rows = option_rows(&RUN);
        for op in RUN.opts {
            for name in op.names {
                let row = rows.iter().find(|r| r.name == *name).unwrap_or_else(|| panic!("{name} is not listed"));
                assert_eq!(row.takes_value, op.kind != Kind::Flag, "{name}");
            }
        }
    }

    #[test]
    fn run_takes_the_command_after_double_dash() {
        let p = ok(&RUN, &["--why", "x", "--eta", "1m", "--", "echo", "-n", "hi"]);
        assert_eq!(p.val("why"), Some("x"));
        assert_eq!(p.pos, ["echo", "-n", "hi"]);
    }

    #[test]
    fn run_remainder_starts_at_the_first_word() {
        let p = ok(&RUN, &["--why", "x", "sleep", "--wait"]);
        assert_eq!(p.pos, ["sleep", "--wait"]);
        assert!(!p.flag("wait"));
    }

    #[test]
    fn long_options_by_prefix_and_equals() {
        let p = ok(&RUN, &["--wh=a b", "--thr", "4", "--ho", "--", "x"]);
        assert_eq!(p.val("why"), Some("a b"));
        assert_eq!(p.int("threads"), Some(4));
        assert!(p.flag("hold"));
        assert!(err(&RUN, &["--fo", "x"]).contains("ambiguous option: --fo could match --force-mem, --force-disk, --follow"));
    }

    #[test]
    fn follow_and_wait_exclude_each_other() {
        let e = err(&RUN, &["--follow", "--wait", "--", "x"]);
        assert!(e.contains("job run: error: argument --wait: not allowed with argument --follow/-f"), "{e}");
    }

    #[test]
    fn missing_positional_and_bad_values() {
        let e = err(&WAIT, &[]);
        assert_eq!(e, format!("{}\njob wait: error: the following arguments are required: id\n", usage_of("wait")));
        assert!(err(&LOGS, &["-n", "x", "a"]).contains("argument -n: invalid int value: 'x'"));
        assert!(err(&RUN, &["--why"]).contains("argument --why: expected one argument"));
        let e = err(&LS, &["--bogus"]);
        assert!(e.contains("job: error: unrecognized arguments: --bogus"), "{e}");
        assert!(err(&AUTO_HELD, &["maybe"]).contains("invalid choice: 'maybe'"));
    }

    #[test]
    fn short_options_and_clusters() {
        let p = ok(&LOGS, &["-f", "-n5", "abc"]);
        assert!(p.flag("follow"));
        assert_eq!(p.int("n"), Some(5));
        assert_eq!(p.id(), "abc");
        let p = ok(&LS, &["-a"]);
        assert!(p.flag("all"));
        let p = ok(&LOGS, &["-fn", "7", "abc"]);
        assert!(p.flag("follow"));
        assert_eq!(p.int("n"), Some(7));
    }

    #[test]
    fn help_is_python_text_with_the_thread_default() {
        match parse(&RUN, &s(&["--help"]), 22) {
            Err(Stop::Help(t)) => {
                assert!(t.contains("(default 22; the kernel shares the cores)"));
                assert!(t.starts_with("usage: job run [-h]"));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn negative_numbers_are_values() {
        let p = ok(&RUN, &["--nice", "-1", "--", "x"]);
        assert_eq!(p.int("nice"), Some(-1));
    }
}
