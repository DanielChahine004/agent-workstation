//! The add-on code this program ships that runs in the dashboard's own origin, and whether an installed add-on is that code.
//! Only such an add-on may be installed while the VPN sign-in view is open (`web::vpn_view`): the view's typed text is in that
//! origin. Flow: the view (and `/api/addons`) asks for each add-on with a script or a worker -> its files are read now and their
//! SHA-256 compared with the files built into this program.

use super::manifest::{self, Manifest};
use super::FolderApp;
use ring::digest::{digest, SHA256};

/// One add-on as built in. `files` are all that runs in the dashboard's origin: the inject script, the worker, and what they load.
struct Shipped {
    name: &'static str,
    inject: &'static str,
    worker: Option<&'static str>,
    files: &'static [(&'static str, &'static [u8])],
}

macro_rules! file {
    ($app:literal, $name:literal) => {
        ($name, include_bytes!(concat!("../../../apps/", $app, "/", $name)).as_slice())
    };
}

const SHIPPED: [Shipped; 2] = [
    Shipped { name: "push", inject: "inject.js", worker: Some("sw.js"), files: &[file!("push", "inject.js"), file!("push", "sw.js")] },
    // inject.js loads voice_audio.js with a script tag
    Shipped { name: "voice", inject: "inject.js", worker: None, files: &[file!("voice", "inject.js"), file!("voice", "voice_audio.js")] },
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
    let Some(s) = SHIPPED.iter().find(|s| s.name == app.name) else { return Some(Unfit::Foreign(app.name.clone())) };
    let declared = m.inject.as_deref().is_none_or(|i| i == s.inject) && m.service_worker.as_deref().is_none_or(|w| Some(w) == s.worker);
    let same = |(name, built): &(&str, &[u8])| {
        // fallback: a file that cannot be read is not the shipped one: the view is refused and names the add-on
        let now = manifest::file_in(&app.dir, name).ok().and_then(|p| std::fs::read(p).ok());
        now.is_some_and(|now| digest(&SHA256, &now).as_ref() == digest(&SHA256, built).as_ref())
    };
    (!declared || !s.files.iter().all(same)).then(|| Unfit::Changed(app.name.clone()))
}

/// The Subresource Integrity value of the shipped inject script of an add-on that is fit, so the browser runs those bytes or none.
pub fn integrity(app: &FolderApp, m: &Manifest) -> Option<String> {
    if m.inject.is_none() || unfit(app, m).is_some() {
        return None;
    }
    let s = SHIPPED.iter().find(|s| s.name == app.name)?;
    let (_, built) = s.files.iter().find(|(n, _)| *n == s.inject)?;
    let mut b64 = crate::push::crypto::b64u(digest(&SHA256, built).as_ref()).replace('-', "+").replace('_', "/");
    while !b64.len().is_multiple_of(4) {
        b64.push('=');
    }
    Some(format!("sha256-{b64}"))
}
