//! Help and usage texts: Python's argparse output at width 100, kept in `assets/help/` (made once from `job.py <cmd> --help`).
//! A command's usage is the part of its text before the first blank line. `{THREADS}` in the `run` text is the thread default of
//! this machine.

pub fn help(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "run" => include_str!("../../assets/help/run.txt"),
        "sealed" | "sealed status" | "sealed generated" => include_str!("../../assets/help/sealed.txt"),
        "ls" => include_str!("../../assets/help/ls.txt"),
        "wait" => include_str!("../../assets/help/wait.txt"),
        "logs" => include_str!("../../assets/help/logs.txt"),
        "stop" => include_str!("../../assets/help/stop.txt"),
        "pause" => include_str!("../../assets/help/pause.txt"),
        "resume" => include_str!("../../assets/help/resume.txt"),
        "mem" => include_str!("../../assets/help/mem.txt"),
        "hold-ok" => include_str!("../../assets/help/hold-ok.txt"),
        "needs-ok" => include_str!("../../assets/help/needs-ok.txt"),
        "start" => include_str!("../../assets/help/start.txt"),
        "again" => include_str!("../../assets/help/again.txt"),
        "reattach" => include_str!("../../assets/help/reattach.txt"),
        "repoint" => include_str!("../../assets/help/repoint.txt"),
        "top" => include_str!("../../assets/help/top.txt"),
        "show" => include_str!("../../assets/help/show.txt"),
        "json" => include_str!("../../assets/help/json.txt"),
        "prune" => include_str!("../../assets/help/prune.txt"),
        "du" => include_str!("../../assets/help/du.txt"),
        "features" => include_str!("../../assets/help/features.txt"),
        "perf-probe" => include_str!("../../assets/help/perf-probe.txt"),
        "mem-log" => include_str!("../../assets/help/mem-log.txt"),
        "serve" => include_str!("../../assets/help/serve.txt"),
        "memguard" => include_str!("../../assets/help/memguard.txt"),
        "auto-held" => include_str!("../../assets/help/auto-held.txt"),
        "install" => include_str!("../../assets/help/install.txt"),
        "uninstall" => include_str!("../../assets/help/uninstall.txt"),
        "use" => include_str!("../../assets/help/use.txt"),
        "update" => include_str!("../../assets/help/update.txt"),
        "version" => include_str!("../../assets/help/version.txt"),
        "_restart" => include_str!("../../assets/help/_restart.txt"),
        "step" | "step add" | "step set" | "step list" | "step show" | "step sources" => include_str!("../../assets/help/step.txt"),
        "wait-item" | "wait-item add" | "wait-item set" | "wait-item done" => include_str!("../../assets/help/wait-item.txt"),
        "person" | "person add" | "person set" | "person note" | "person add-item" | "person list" | "person show" | "person you" => include_str!("../../assets/help/person.txt"),
        "tell" => include_str!("../../assets/help/tell.txt"),
        "testproof" => include_str!("../../assets/help/testproof.txt"),
        "who" => include_str!("../../assets/help/who.txt"),
        "agent" => include_str!("../../assets/help/agent.txt"),
        "mcp" => include_str!("../../assets/help/mcp.txt"),
        "command" => include_str!("../../assets/help/command.txt"),
        "review" => include_str!("../../assets/help/review.txt"),
        "command propose" => include_str!("../../assets/help/command-propose.txt"),
        "command ls" => include_str!("../../assets/help/command-ls.txt"),
        "command dismiss" => include_str!("../../assets/help/command-dismiss.txt"),
        "session" => include_str!("../../assets/help/session.txt"),
        "session propose" => include_str!("../../assets/help/session-propose.txt"),
        "session ls" => include_str!("../../assets/help/session-ls.txt"),
        "session dismiss" => include_str!("../../assets/help/session-dismiss.txt"),
        _ => return None,
    })
}

/// `job --help`: Python's text, which lists every command of the final tool.
pub const TOP: &str = include_str!("../../assets/help/main.txt");

/// `job --help`; without `python_cli` the commands of `NOT_BUILT` are left out of the usage lines and the command list.
pub fn top(show_unbuilt: bool) -> String {
    if show_unbuilt {
        return TOP.to_string();
    }
    let hidden = |n: &str| super::args::NOT_BUILT.contains(&n);
    let mut out = String::new();
    let mut skipping = false;
    for line in TOP.lines() {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if t.starts_with('{') && t.contains("run,") {
            let (open, rest) = t.split_at(1);
            let (names, tail) = rest.split_once('}').expect("closing brace");
            let keep: Vec<&str> = names.split(',').filter(|n| !hidden(n)).collect();
            out.push_str(&format!("{}{open}{}}}{tail}\n", " ".repeat(indent), keep.join(",")));
            continue;
        }
        if indent == 4 && !t.is_empty() {
            let name = t.split_whitespace().next().expect("word");
            skipping = hidden(name);
        } else if indent < 4 {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn hidden_commands_leave_the_help() {
        let t = super::top(false);
        for c in super::super::args::NOT_BUILT {
            assert!(!t.contains(&format!("\n    {c} ")), "{c} still listed");
            assert!(!t.contains(&format!(",{c},")) && !t.contains(&format!("{{{c},")) && !t.contains(&format!(",{c}}}")), "{c} still in usage");
        }
        assert!(t.contains("    run ") && t.contains("    memguard "), "{t}");
        assert!(t.contains("options:\n  -h, --help"), "{t}");
        assert_eq!(super::top(true), super::TOP);
    }
}
