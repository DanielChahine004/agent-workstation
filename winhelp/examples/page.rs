//! Prints the stopped page with a sample record, to look at it in a browser: `cargo run --example page > page.html`.

use workstation_helper::page::{render, View};
use workstation_helper::record::{Entry, Kind};

fn main() {
    let now = workstation_helper::now();
    let stop = now - 7 * 60;
    let entries = [
        Entry { at: now - 5 * 3600, kind: Kind::HelperStarted, detail: workstation_helper::VERSION.into() },
        Entry { at: stop, kind: Kind::LinuxStopped, detail: String::new() },
    ];
    let v = View { since: Some(stop), since_before: false, starting: false, handing_over: false, port: 8765, entries: &entries };
    print!("{}", render(&v));
}
