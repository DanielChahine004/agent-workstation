//! Prints the stopped page with a sample record, to look at it in a browser: `cargo run --example page > page.html`.

use workstation_helper::page::{render, View};
use workstation_helper::record::{Entry, Kind};

fn main() {
    let now = workstation_helper::now();
    let stop = now - 7 * 60;
    let entries = [
        Entry { at: now - 5 * 3600, kind: Kind::HelperStarted, detail: workstation_helper::VERSION.into() },
        Entry { at: now - 5 * 3600 + 2, kind: Kind::SignInStart, detail: String::new() },
        Entry { at: now - 5 * 3600 + 9, kind: Kind::LinuxUp, detail: String::new() },
        Entry { at: stop, kind: Kind::LinuxStopped, detail: String::new() },
    ];
    let v = View { since: Some(stop), starting: false, port: 8765, entries: &entries };
    print!("{}", render(&v, "0123456789abcdef0123456789abcdef"));
}
