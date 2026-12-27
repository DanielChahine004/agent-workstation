//! Writes the VPN status lines the dashboard parses, one file per state (and per step for the states of a run that is going), as
//! `Status::line()` prints them: `cargo run --example vpn_fixtures -- DIR`. Each line is read back with `Status::from_json`.

use std::path::Path;
use workstation_helper::vpn::{State, Status, Step, APPROVAL_DO, MANUAL_DO, PASSWORD_DO};

fn status(state: State, step: Option<Step>, live: bool, error: Option<&str>, do_: Option<&str>) -> Status {
    Status { state, step, since: 1_798_000_000, live, error: error.map(String::from), do_: do_.map(String::from), warning: None, run: 7 }
}

/// Every (file name, status) pair: one per state, and one per step for the going states.
fn all() -> Vec<(String, Status)> {
    let mut out = Vec::new();
    let mut add = |s: Status| {
        let name = format!("{}_{}.json", s.state.name(), s.step.map_or("none", |x| x.name()));
        out.push((name, s));
    };
    add(status(State::Idle, None, false, None, None));
    for step in Step::ALL {
        add(status(State::Running, Some(step), true, None, None));
        add(status(State::PasswordNeeded, Some(step), true, None, Some(PASSWORD_DO)));
        add(status(State::WaitingForApproval, Some(step), true, None, Some(APPROVAL_DO)));
    }
    // manual mode: the portal's page shows and the user taps the buttons in the live view
    add(status(State::PasswordNeeded, Some(Step::Portal), true, None, Some(MANUAL_DO)));
    add(status(State::ConnectedClientStarted, None, false, None, None));
    add(status(State::ChromeAsked, Some(Step::Client), false, Some("Chrome asked to open the VPN client and is waiting for someone"), None));
    add(status(State::Failed, Some(Step::Portal), false, Some("timed out after 300 s waiting for the VPN page"), None));
    add(status(State::Refused, None, false, Some("too soon after the last start"), None));
    out
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: vpn_fixtures DIR");
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("cannot create the folder");
    let mut seen = std::collections::BTreeSet::new();
    for (name, s) in all() {
        // two statuses of one name (the manual portal line) get their own file
        let name = if seen.insert(name.clone()) { name } else { name.replace(".json", "_manual.json") };
        let line = s.line();
        assert_eq!(Status::from_json(&line).expect("a line it wrote cannot be read back"), s, "{name}");
        std::fs::write(dir.join(&name), format!("{line}\n")).expect("cannot write a fixture");
        println!("{name}");
    }
}
