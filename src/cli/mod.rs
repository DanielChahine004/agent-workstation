//! Command dispatch. Modules point down only: `cli` -> `run` -> `core`.

pub mod app;
pub mod away;
pub mod args;
pub mod cluster;
pub mod commands;
pub mod cores;
pub mod ctx;
pub mod evidence;
pub mod facts;
pub mod held;
pub mod help;
pub mod install;
pub mod loops;
pub mod numtrail;
pub mod out;
pub mod register;
pub mod sealed;
pub mod status;
pub mod step;
pub mod tell;
pub mod testproof;
pub mod text;
pub mod versions;
pub mod waititem;

use args::{parse, spec_of, Stop, NOT_BUILT};
use ctx::{py_repr, Ctx, Fail, Res};
use std::process::ExitCode;

/// Entry point of the binary.
pub fn main() -> ExitCode {
    crate::core::exe::remember();
    quiet_broken_pipe();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("_exec") => {
            RUNNER.store(true, std::sync::atomic::Ordering::SeqCst);
            return match args.as_slice() {
                [_, id] => crate::run::exec::main(id),
                _ => usage_error(&format!("{}\njob _exec: error: the following arguments are required: id\n", args::top_usage())),
            }
        }
        Some("_handover") => {
            // a waiting runner asks the updated binary whether it can take its job over (run/handover.rs)
            let [_, id] = args.as_slice() else { return usage_error("job _handover: error: the following arguments are required: id\n") };
            return match crate::run::handover::answer(id) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("job _handover {id}: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Some("_supervise") => {
            // the posix back-end's add-on commands run under this (web/apps/supervise.rs)
            return crate::web::apps::supervise::main(&args[1..]);
        }
        Some("_push") => {
            // the command of the push add-on (apps/push, src/push): `init` makes its state, `serve` watches and sends
            return ExitCode::from(crate::push::main(&args[1..]) as u8);
        }
        Some("_voice-guard") => {
            // the PreToolUse hook of a voice delivery run (web/voice_guard.rs): exit 2 denies the call
            return match args.as_slice() {
                [_, dir] => ExitCode::from(crate::web::voice_guard::hook_main(std::path::Path::new(dir), &mut std::io::stdin()) as u8),
                _ => {
                    eprintln!("Denied: the guard failed (usage: job _voice-guard DIR)");
                    ExitCode::from(2)
                }
            };
        }
        None => return usage_error(&format!("{}\njob: error: the following arguments are required: sub\n", args::top_usage())),
        Some("--version") => {
            println!("job {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--state-format") => {
            // the highest state format this binary reads: `job use` asks it before switching to this binary
            println!("{}", crate::core::versions::STATE_FORMAT);
            return ExitCode::SUCCESS;
        }
        Some("-h" | "--help") => {
            print!("{}", help::top(args::show_unbuilt()));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    // The servers' stderr is their log and keeps a line per fallback; `JOB_FALLBACK_ALL=1` asks the same of any command.
    let every_line = matches!(args[0].as_str(), "serve" | "memguard" | "mcp") || std::env::var("JOB_FALLBACK_ALL").is_ok_and(|v| v == "1");
    let summed = (!every_line).then(crate::core::fallback::sum_repeats);
    let code = match run(&args) {
        Ok(code) => exit(code),
        Err(Fail::Code(c)) => exit(c),
        Err(Fail::Msg(m)) => {
            eprintln!("{m}");
            ExitCode::from(1)
        }
        Err(Fail::Core(e)) => {
            eprintln!("job: {e}");
            ExitCode::from(1)
        }
    };
    drop(summed);
    code
}

fn exit(code: i32) -> ExitCode {
    ExitCode::from(code.clamp(0, 255) as u8)
}

fn usage_error(text: &str) -> ExitCode {
    eprint!("{text}");
    ExitCode::from(2)
}

static RUNNER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Python ends quietly when the reader of its output goes away (`job logs -f | head`); so does this program. The runner
/// (`_exec`) is exempt: a broken pipe there is a fault in the job's run and must not look like a clean end.
fn quiet_broken_pipe() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.to_string();
        if (msg.contains("Broken pipe") || msg.contains("os error 32")) && !RUNNER.load(std::sync::atomic::Ordering::SeqCst) {
            crate::core::fallback::flush();
            std::process::exit(0);
        }
        prev(info);
    }));
}

/// A command this tool has not ported runs in the Python CLI named by the config key `python_cli` (`JOB_PYTHON_CLI`): an explicit
/// fallback, logged on stderr and counted each time (`job: fallback #N`), and an error naming the key when the key is unset. The
/// Python CLI replaces this process (exec), so its exit code is this command's; it gets this config's state folder as `JOBS_STATE`.
fn python_cli(cmd: &str, args: &[String]) -> Res<i32> {
    use std::os::unix::process::CommandExt;
    let ctx = Ctx::load()?;
    let Some(line) = ctx.cfg.python_cli.as_deref() else {
        return Err(Fail::Msg(format!("job: `{cmd}` is not built in the Rust tool, and no Python CLI is configured to run it: set `python_cli` (JOB_PYTHON_CLI) in the config to a command line such as `/usr/bin/python3 ~/opt/jobs/job.py`")));
    };
    let words: Vec<&str> = line.split_whitespace().collect();
    let Some((exe, lead)) = words.split_first() else {
        return Err(Fail::Msg("job: the config key `python_cli` (JOB_PYTHON_CLI) is empty".into()));
    };
    crate::core::fallback::used("python CLI", format!("`job {cmd}` is not built in the Rust tool"), &format!("the Python CLI `{line}` (config key python_cli)"));
    // exec replaces this process, so no later point can print the held repeats
    crate::core::fallback::flush();
    let err = std::process::Command::new(crate::core::testrun::program(exe).map_err(Fail::Msg)?).args(lead).args(args).env("JOBS_STATE", ctx.state.dir()).exec();
    Err(Fail::Msg(format!("job: cannot run the Python CLI `{line}` (config key python_cli) for `{cmd}`: {err}")))
}

fn run(args: &[String]) -> Res<i32> {
    let cmd = args[0].as_str();
    if cmd == "command" {
        let ctx = Ctx::load()?;
        ctx.state.ensure_dirs()?;
        return crate::cmdcard::cli::cmd_command(&ctx, &args[1..]);
    }
    if cmd == "review" {
        let ctx = Ctx::load()?;
        ctx.state.ensure_dirs()?;
        return crate::review::cli::cmd_review(&ctx, &args[1..]);
    }
    if cmd == "session" {
        let ctx = Ctx::load()?;
        ctx.state.ensure_dirs()?;
        return crate::gocard::cli::cmd_session(&ctx, &args[1..]);
    }
    // needs no config: it reads and writes only the project's own plan folder
    if cmd == "step" {
        return step::cmd_step(&args[1..]);
    }
    if cmd == "wait-item" {
        return waititem::cmd_wait_item(&args[1..]);
    }
    // `status` reads only the file beside the folder; `generated` reads the job record too
    if cmd == "sealed" {
        return sealed::cmd_sealed(&args[1..]);
    }
    // before anything slow: the hooks of a loop run at every turn end and question
    if cmd == "loop" {
        return loops::cmd_loop(&args[1..]);
    }
    if cmd == "away" {
        return away::cmd_away(&args[1..]);
    }
    if cmd == "app" {
        return app::cmd_app(&Ctx::load()?, &args[1..]);
    }
    let Some(spec) = spec_of(cmd) else {
        if NOT_BUILT.contains(&cmd) {
            return python_cli(cmd, args);
        }
        eprint!(
            "{}\njob: error: argument sub: invalid choice: {} (choose from {})\n",
            args::top_usage(),
            py_repr(cmd),
            args::choices().iter().map(|c| py_repr(c)).collect::<Vec<_>>().join(", ")
        );
        return Err(Fail::Code(2));
    };
    // `--help` shows the thread default of this machine, so the config is read first.
    let ctx = Ctx::load()?;
    let threads = crate::run::platform::budget_here(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?;
    let p = match parse(spec, &args[1..], threads) {
        Ok(p) => p,
        Err(Stop::Help(t)) => {
            print!("{t}");
            return Ok(0);
        }
        Err(Stop::Usage(t)) => {
            eprint!("{t}");
            return Err(Fail::Code(2));
        }
    };
    // The preview server reads the live state and changes nothing: the flag is set before the first write below and before any thread.
    // `job memguard` under JOB_SHADOW=1 is refused by `cmd_memguard`: a guard that freezes and thaws is no preview
    if (spec.cmd == "serve" && p.flag("shadow")) || (matches!(spec.cmd, "serve" | "memguard" | "install" | "uninstall") && std::env::var("JOB_SHADOW").is_ok_and(|v| v == "1")) {
        crate::core::state::set_shadow();
    }
    // the installer makes its own folders and records each one, so uninstall can leave the machine as it was
    if !crate::core::state::is_shadow() && !matches!(spec.cmd, "install" | "uninstall") {
        ctx.state.ensure_dirs()?;
    }
    match spec.cmd {
        "run" => commands::cmd_run(&ctx, &p),
        "ls" => commands::cmd_ls(&ctx, &p),
        "top" => commands::cmd_top(&ctx),
        "watch" => commands::cmd_watch(&ctx),
        "show" => commands::cmd_show(&ctx, &p),
        "logs" => commands::cmd_logs(&ctx, &p),
        "wait" if p.pos.len() == 1 && !p.flag("fail_fast") => commands::cmd_wait(&ctx, p.id(), p.flag("through_stall")),
        "wait" => commands::cmd_wait_many(&ctx, &p.pos, p.flag("through_stall"), p.flag("fail_fast")),
        "stop" => commands::cmd_stop(&ctx, &p),
        "pause" => commands::cmd_pause(&ctx, &p),
        "resume" => commands::cmd_resume(&ctx, &p),
        "mem" => commands::cmd_mem(&ctx, &p),
        "json" => commands::cmd_json(&ctx),
        "prune" => commands::cmd_prune(&ctx, &p),
        "start" => commands::cmd_start(&ctx, &p),
        "again" => commands::cmd_again(&ctx, &p),
        "reattach" => commands::cmd_reattach(&ctx, &p),
        "repoint" => commands::cmd_repoint(&ctx, &p),
        "hold-ok" => commands::cmd_hold_ok(&ctx, &p, false),
        "needs-ok" => commands::cmd_hold_ok(&ctx, &p, true),
        "auto-held" => commands::cmd_auto_held(&ctx, &p),
        "du" => commands::cmd_du(&ctx, &p),
        "features" => commands::cmd_features(&ctx, &p),
        "perf-probe" => commands::cmd_perf_probe(&ctx, &p),
        "mem-log" => commands::cmd_mem_log(&ctx, &p),
        "serve" => commands::cmd_serve(ctx, &p),
        "memguard" => commands::cmd_memguard(&ctx),
        "install" => install::cmd_install(&ctx, &p),
        "uninstall" => install::cmd_uninstall(&ctx, &p),
        "agent" => commands::cmd_agent(&ctx, &p),
        "tell" => tell::cmd_tell(&ctx, &p),
        "testproof" => testproof::cmd_testproof(&ctx, &p),
        "who" => crate::agents::who::cmd_who(&ctx, &crate::agents::who::WhoArgs { roster: p.val("roster"), json: p.flag("json"), objectives: p.flag("objectives") }),
        "use" => versions::cmd_use(&ctx, &p),
        "update" => versions::cmd_update(&ctx, &p),
        "version" => versions::cmd_version(&ctx, &p),
        "_restart" => versions::cmd_restart(&ctx, &p),
        "mcp" => crate::agents::mcp::cmd_mcp(&ctx),
        other => Err(Fail::Msg(format!("job: command `{other}` has no handler"))),
    }
}
