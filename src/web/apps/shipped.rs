//! The add-ons this program ships that run code in the dashboard's own origin, and whether an installed one is that copy.
//! The VPN sign-in view (`web::vpn_view`) opens only while every add-on with a script or a worker is such a copy, and only while the
//! push add-on, which tells the phone of the view, is one. Flow: the view asks -> the files are read now and their SHA-256
//! compared with the files built into this program.

use super::manifest::{self, Manifest};
use super::FolderApp;
use ring::digest::{digest, SHA256};

/// One add-on as built in: every file that says what runs or runs, in the dashboard's origin or as the add-on's command.
struct Shipped {
    name: &'static str,
    files: &'static [(&'static str, &'static [u8])],
}

macro_rules! file {
    ($app:literal, $name:literal) => {
        ($name, include_bytes!(concat!("../../../apps/", $app, "/", $name)).as_slice())
    };
}

const SHIPPED: [Shipped; 2] = [
    Shipped { name: "push", files: &[file!("push", "app.toml"), file!("push", "serve.sh"), file!("push", "inject.js"), file!("push", "sw.js")] },
    // inject.js loads voice_audio.js with a script tag
    Shipped { name: "voice", files: &[file!("voice", "app.toml"), file!("voice", "server.py"), file!("voice", "inject.js"), file!("voice", "voice_audio.js")] },
];

/// Why an add-on with a script or a worker may not be installed while a view is open.
#[derive(Debug, Clone, PartialEq)]
pub enum Unfit {
    /// Not one that this program ships.
    Foreign(String),
    /// Shipped by name, but its files or its app.toml differ from the copy in this program.
    Changed(String),
}

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unfit::Foreign(name) => f.write_str(name),
            Unfit::Changed(name) => write!(f, "{name} (changed since install)"),
        }
    }
}

/// None when the add-on has no code in the dashboard's origin or is the shipped one, byte for byte, as its files are now.
pub fn unfit(app: &FolderApp, m: &Manifest) -> Option<Unfit> {
    if m.inject.is_none() && m.service_worker.is_none() {
        return None;
    }
    differs(app)
}

/// None when the add-on in this folder is the shipped one of its name.
pub fn differs(app: &FolderApp) -> Option<Unfit> {
    let Some(s) = SHIPPED.iter().find(|s| s.name == app.name) else { return Some(Unfit::Foreign(app.name.clone())) };
    let same = |(name, built): &(&str, &[u8])| {
        // fallback: a file that cannot be read is not the shipped one: the view is refused and names the add-on
        let now = manifest::file_in(&app.dir, name).ok().and_then(|p| std::fs::read(p).ok());
        now.is_some_and(|now| digest(&SHA256, &now).as_ref() == digest(&SHA256, built).as_ref())
    };
    (!s.files.iter().all(same)).then(|| Unfit::Changed(app.name.clone()))
}
