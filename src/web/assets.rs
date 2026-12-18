//! The page files embedded at build time (build.rs: `web/index.html`, `web/map.js`, `web/sw.js`, `web/fonts/*.woff2`), the icons, and the
//! manifest. Versions come from the bytes: ETag = `sha1(bytes)[:16]`, `web_ver` = a hash of every embedded file.

use serde_json::json;
use sha1::{Digest, Sha1};
use std::collections::HashMap;

include!(concat!(env!("OUT_DIR"), "/web_files.rs"));

pub const ICONS: &[(&str, &[u8], u32, &str)] = &[
    ("icon-192.png", include_bytes!("../../assets/icons/icon-192.png"), 192, "any"),
    ("icon-512.png", include_bytes!("../../assets/icons/icon-512.png"), 512, "any"),
    ("icon-maskable-512.png", include_bytes!("../../assets/icons/icon-maskable-512.png"), 512, "maskable"),
];

pub fn sha1_hex(parts: &[&[u8]]) -> String {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The preview server's icons: the same files, tinted red with a "P" (tools/make_preview_icons.py).
pub const PREVIEW_ICONS: &[(&str, &[u8], u32, &str)] = &[
    ("icon-192.png", include_bytes!("../../assets/icons/preview-192.png"), 192, "any"),
    ("icon-512.png", include_bytes!("../../assets/icons/preview-512.png"), 512, "any"),
    ("icon-maskable-512.png", include_bytes!("../../assets/icons/preview-maskable-512.png"), 512, "maskable"),
];

pub const PREVIEW_BANNER: &str = "Rust preview: read only, not the real dashboard";
pub const PREVIEW_TITLE: &str = "Preview \u{b7} ";

/// What the preview server puts into the page: a fixed red banner, the title prefix (kept when the page sets its own title), and
/// room under the banner for the sticky header. The page files in `web/` stay as they are.
fn preview_page(body: &str) -> String {
    let old = "<title>Workstation Jobs</title>";
    assert_eq!(body.matches(old).count(), 1, "web/index.html has one {old}");
    let body = body.replace(old, &format!("<title>{PREVIEW_TITLE}Workstation Jobs</title>"));
    let inject = format!(
        "<style>body{{padding-top:30px}}.top{{top:calc(30px + env(safe-area-inset-top,0px))!important}}\
#preview-banner{{position:fixed;top:0;left:0;right:0;height:30px;line-height:30px;z-index:2147483647;background:#c81414;color:#fff;\
font:600 14px/30px system-ui,sans-serif;text-align:center;pointer-events:none}}</style>\
<div id=\"preview-banner\">{PREVIEW_BANNER}</div>\
<script>(function(){{var p=\"{PREVIEW_TITLE}\";function f(){{if(document.title.indexOf(p)!==0)document.title=p+document.title}}\
f();new MutationObserver(f).observe(document.querySelector(\"title\"),{{childList:true,characterData:true,subtree:true}})}})()</script>"
    );
    format!("{inject}{body}")
}

/// One served file: its bytes and ETag.
pub struct Asset {
    pub body: Vec<u8>,
    pub etag: String,
}

pub struct Assets {
    /// Version of the whole page: an open page that sees it change reloads itself.
    pub web_ver: String,
    pub index: Asset,
    pub map_js: Asset,
    pub sw_js: Asset,
    /// `fonts/<name>.woff2` -> file.
    pub fonts: HashMap<String, Asset>,
    pub manifest: Vec<u8>,
    /// The icons served: the dashboard's, or the preview's.
    pub icons: &'static [(&'static str, &'static [u8], u32, &'static str)],
    /// The icons' cache key in URLs, fixed by their bytes (a phone keeps an icon URL for a day).
    pub icon_v: u64,
}

fn file(name: &str) -> &'static [u8] {
    // fallback: an embedded file that is missing is a build error: panic names it
    FILES.iter().find(|(n, _)| *n == name).unwrap_or_else(|| panic!("the build embeds {name}")).1
}

fn asset(body: Vec<u8>) -> Asset {
    let etag = sha1_hex(&[&body])[..16].to_string();
    Asset { body, etag }
}

/// The page as the Artifact host would frame it; `build` is written into it so a copy opened later knows its build.
fn page_html(body: &str, icon_v: u64, build: &str) -> String {
    let scripts = {
        let q = build; // hex: needs no escaping
        body.replace("<script src=\"/map.js\"></script>", &format!("<script src=\"/map.js?v={q}\"></script>"))
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\">\
<meta name=\"build\" content=\"{build}\">\
<link rel=\"manifest\" href=\"/manifest.webmanifest\">\
<meta name=\"theme-color\" content=\"#f2f4f7\" media=\"(prefers-color-scheme: light)\">\
<meta name=\"theme-color\" content=\"#0f1318\" media=\"(prefers-color-scheme: dark)\">\
<link rel=\"apple-touch-icon\" href=\"/icon-maskable-512.png?v={icon_v}\">\
<style>:root{{color-scheme:light}}body{{margin:0}}img{{max-width:100%}}[hidden]{{display:none!important}}</style></head><body>{scripts}</body></html>"
    )
}

impl Assets {
    pub fn load() -> Assets {
        Assets::load_for(crate::core::state::is_shadow())
    }

    pub fn load_for(preview: bool) -> Assets {
        let icons = if preview { PREVIEW_ICONS } else { ICONS };
        let all: Vec<&[u8]> = FILES.iter().flat_map(|(n, b)| [n.as_bytes(), *b]).collect();
        let web_ver = sha1_hex(&all);
        let icon_bytes: Vec<&[u8]> = icons.iter().map(|i| i.1).collect();
        let icon_v = 1_000_000_000 + u64::from_str_radix(&sha1_hex(&icon_bytes)[..8], 16).expect("hex") % 1_000_000_000;
        let body = std::str::from_utf8(file("index.html")).expect("web/index.html is UTF-8");
        let page = page_html(&if preview { preview_page(body) } else { body.to_string() }, icon_v, &web_ver);
        let icon = |f: &str, n: u32, purpose: &str| json!({"src": format!("/{f}?v={icon_v}"), "sizes": format!("{n}x{n}"), "type": "image/png", "purpose": purpose});
        let name = if preview { "Workstation (Rust preview)" } else { "Workstation" };
        let manifest = json!({
            "name": name, "short_name": name, "start_url": "/", "scope": "/", "display": "standalone",
            "background_color": "#0f1318", "theme_color": "#0f1318",
            "icons": icons.iter().map(|(f, _, n, p)| icon(f, *n, p)).collect::<Vec<_>>(),
        });
        let fonts = FILES.iter().filter(|(n, _)| n.starts_with("fonts/")).map(|(n, b)| (n.to_string(), asset(b.to_vec()))).collect();
        Assets {
            web_ver,
            index: asset(page.into_bytes()),
            map_js: asset(file("map.js").to_vec()),
            sw_js: asset(file("sw.js").to_vec()),
            fonts,
            manifest: serde_json::to_vec(&manifest).expect("a JSON value always serialises"),
            icons,
            icon_v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_is_framed_and_versioned() {
        let html = page_html("<p>x</p><script src=\"/map.js\"></script>", 1234567890, "abc");
        assert!(html.starts_with("<!doctype html><html><head><meta charset=\"utf-8\">"));
        assert!(html.contains("<meta name=\"build\" content=\"abc\">"));
        assert!(html.contains("<script src=\"/map.js?v=abc\"></script>"));
        assert!(html.contains("/icon-maskable-512.png?v=1234567890"));
        assert!(html.ends_with("</body></html>"));
    }

    #[test]
    fn embedded_files_load() {
        let a = Assets::load();
        assert_eq!(a.web_ver.len(), 40);
        assert!(a.icon_v >= 1_000_000_000 && a.icon_v < 2_000_000_000);
        assert!(!a.fonts.is_empty() && a.fonts.keys().all(|k| k.starts_with("fonts/") && k.ends_with(".woff2")));
        let m: serde_json::Value = serde_json::from_slice(&a.manifest).unwrap();
        assert_eq!(m["icons"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn icons_are_the_png_files() {
        for (_, b, _, _) in ICONS {
            assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n");
        }
    }
}
