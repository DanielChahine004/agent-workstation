//! Windows drive trees: the embedded `winscan.py` that measures a drive on the Windows side, and the tree work the server does
//! with its answer (job.py `du_to_tree`, `graft_wsl`, `WIN_SYSTEM`, 2991-3036; `winscan.prune`).

use serde_json::{json, Map, Value};

/// The script the server pipes to the Windows Python (`python.exe -I - C:\`): one thread, idle priority, stdlib only.
pub const SCRIPT: &str = include_str!("../../assets/winscan.py");

/// Folders a Windows drive keeps for the system itself (job.py `WIN_SYSTEM`): the page draws them apart.
const WIN_SYSTEM: [&str; 10] = [
    "windows", "program files", "program files (x86)", "programdata", "pagefile.sys", "hiberfil.sys", "swapfile.sys", "$recycle.bin", "system volume information",
    "recovery",
];

/// A folder or file in a size tree. `f` marks a file listed on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub n: String,
    pub s: u64,
    pub c: Vec<Node>,
    pub f: bool,
}

/// winscan.py `prune`: at most `top` children of `floor` bytes or more per folder (the rest fold into `o`), nothing deeper than
/// `max_depth`. (The `keep` paths of winscan.py are used on the Windows side only.)
pub fn prune(node: &Node, depth: usize, top: usize, floor: u64, max_depth: usize) -> Value {
    let mut ranked: Vec<&Node> = node.c.iter().collect();
    ranked.sort_by_key(|k| std::cmp::Reverse(k.s)); // stable, as Python's sorted
    let mut chosen: Vec<&Node> = ranked.into_iter().filter(|k| k.s >= floor).take(top).collect();
    if depth >= max_depth {
        chosen.clear();
    }
    let mut out = Map::new();
    out.insert("n".into(), json!(node.n));
    out.insert("s".into(), json!(node.s));
    if !chosen.is_empty() {
        out.insert("c".into(), Value::Array(chosen.iter().map(|k| prune(k, depth + 1, top, floor, max_depth)).collect()));
    }
    let rest = node.s as i128 - chosen.iter().map(|k| k.s as i128).sum::<i128>();
    if rest > 0 && !node.f {
        out.insert("o".into(), json!(rest as u64));
    }
    if node.f {
        out.insert("f".into(), json!(true));
    }
    Value::Object(out)
}

/// The `du` entries (path, bytes) as a pruned tree of the shape winscan.py makes; None when `/` is not among them.
pub fn du_to_tree(entries: &[(String, u64)], floor: u64) -> Option<Value> {
    // shallowest first (`/` before everything), the order of the entries kept within one depth
    let depth = |p: &str| if p == "/" { -1 } else { p.matches('/').count() as i64 };
    let mut order: Vec<&(String, u64)> = entries.iter().collect();
    order.sort_by_key(|e| depth(&e.0));
    let mut arena: Vec<(Node, Vec<usize>)> = Vec::new();
    let mut at: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (path, size) in order {
        let n = if path == "/" { "/".to_string() } else { path.rsplit('/').next().expect("rsplit yields one piece").to_string() };
        arena.push((Node { n, s: *size, c: vec![], f: false }, vec![]));
        let me = arena.len() - 1;
        at.insert(path, me);
        if path != "/" {
            let parent = match path.rsplit_once('/') {
                Some(("", _)) | None => "/",
                Some((p, _)) => p,
            };
            if let Some(&pi) = at.get(parent) {
                arena[pi].1.push(me);
            }
        }
    }
    fn build(arena: &[(Node, Vec<usize>)], i: usize) -> Node {
        let mut n = arena[i].0.clone();
        n.c = arena[i].1.iter().map(|&k| build(arena, k)).collect();
        n
    }
    let root = *at.get("/")?;
    Some(prune(&build(&arena, root), 0, 12, floor, 8))
}

/// Which node of `tree` is the file called `image_name` (case folded), as the child indices from the root; depth first, as Python's
/// `find`.
fn find_file(node: &Value, image_name: &str, path: &mut Vec<usize>) -> bool {
    if node["f"].as_bool() == Some(true) && node["n"].as_str().is_some_and(|n| n.to_lowercase() == image_name.to_lowercase()) {
        return true;
    }
    if let Some(kids) = node["c"].as_array() {
        for (i, k) in kids.iter().enumerate() {
            path.push(i);
            if find_file(k, image_name, path) {
                return true;
            }
            path.pop();
        }
    }
    false
}

/// Turn the file node `image_name` of a Windows tree into "WSL disk image", holding the Linux tree and the image's empty space.
/// True when the node was found.
pub fn graft_wsl(tree: &mut Value, image_name: &str, linux: Option<&Value>) -> bool {
    let mut path = vec![];
    if !find_file(tree, image_name, &mut path) {
        return false;
    }
    let mut node = &mut *tree;
    for i in path {
        node = &mut node["c"][i];
    }
    let obj = node.as_object_mut().expect("a tree node is an object");
    obj.remove("f");
    obj.insert("n".into(), json!("WSL disk image"));
    obj.insert("k".into(), json!("wsl"));
    if let Some(linux) = linux {
        let size = obj["s"].as_u64().expect("a tree node has a size");
        let used = linux["s"].as_u64().expect("a tree node has a size").min(size);
        // fallback: a leaf node has no children list so none are copied
        let mut kids: Vec<Value> = linux["c"].as_array().cloned().unwrap_or_default(); // a leaf has no `c`: no children
        let kids_sum: u64 = kids.iter().map(|k| k["s"].as_u64().expect("a tree node has a size")).sum();
        let slack = size - used;
        if slack > 0 {
            kids.push(json!({"n": "empty space in the image", "s": slack, "k": "empty"}));
        }
        obj.insert("c".into(), Value::Array(kids));
        if used > kids_sum {
            obj.insert("o".into(), json!(used - kids_sum));
        }
    }
    true
}

/// Mark the drive's system folders (`k` = `win`), as the page draws them apart.
pub fn mark_system(tree: &mut Value) {
    if let Some(kids) = tree["c"].as_array_mut() {
        for c in kids {
            // fallback: a node without a name is no system folder
            let low = c["n"].as_str().map(str::to_lowercase).unwrap_or_default();
            if WIN_SYSTEM.contains(&low.as_str()) {
                c.as_object_mut().expect("a tree node is an object").insert("k".into(), json!("win"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn entry(p: &str, s: u64) -> (String, u64) {
        (p.to_string(), s)
    }

    #[test]
    fn the_script_is_the_one_python_pipes() {
        // the first line of ~/opt/jobs/winscan.py (commit 36e2476, unchanged since)
        assert!(SCRIPT.starts_with("r\"\"\"Folder sizes of one Windows drive, as a pruned tree."));
        assert!(SCRIPT.contains("def prune("));
    }

    #[test]
    fn du_entries_become_a_pruned_tree() {
        // expected values worked out by hand from winscan.prune(top=12, floor, max_depth=8):
        // / 1000 MiB holds /a 600 and /b 300 and /c 10 (under the 256 MiB floor); /a holds /a/x 500
        let e = vec![entry("/a/x", 500 * MIB), entry("/", 1000 * MIB), entry("/b", 300 * MIB), entry("/a", 600 * MIB), entry("/c", 10 * MIB)];
        let t = du_to_tree(&e, 256 * MIB).unwrap();
        assert_eq!(
            t,
            json!({"n": "/", "s": 1000 * MIB, "o": 100 * MIB, "c": [
                {"n": "a", "s": 600 * MIB, "o": 100 * MIB, "c": [{"n": "x", "s": 500 * MIB, "o": 500 * MIB}]},
                {"n": "b", "s": 300 * MIB, "o": 300 * MIB}
            ]})
        );
    }

    #[test]
    fn a_list_with_no_root_has_no_tree() {
        assert_eq!(du_to_tree(&[entry("/a", 1)], 0), None);
    }

    #[test]
    fn depth_and_top_cut_the_tree() {
        let kid = |n: &str, s: u64| Node { n: n.into(), s, c: vec![], f: false };
        let mut root = kid("/", 2000);
        root.c = (0..15).map(|i| kid(&format!("k{i}"), 100 - i)).collect();
        let v = prune(&root, 0, 12, 0, 8);
        assert_eq!(v["c"].as_array().unwrap().len(), 12); // at most `top`: the sizes 100 down to 89 add to 1134
        assert_eq!(v["o"], json!(2000 - 1134));
        let deep = prune(&root, 8, 12, 0, 8);
        assert!(deep.get("c").is_none()); // nothing under max_depth
        assert_eq!(deep["o"], json!(2000));
    }

    fn windows_tree() -> Value {
        json!({"n": "C:", "s": 900, "c": [
            {"n": "Windows", "s": 300},
            {"n": "Users", "s": 500, "c": [{"n": "ext4.vhdx", "s": 400, "f": true}], "o": 100}
        ]})
    }

    #[test]
    fn the_image_file_becomes_the_wsl_disk() {
        let mut t = windows_tree();
        // the Linux side: 250 used, two folders of 100 and 50 (so 100 is "other")
        let linux = json!({"n": "/", "s": 250, "c": [{"n": "home", "s": 100}, {"n": "opt", "s": 50}]});
        assert!(graft_wsl(&mut t, "EXT4.VHDX", Some(&linux))); // the name matches in any letter case
        let img = &t["c"][1]["c"][0];
        assert_eq!(
            *img,
            json!({"n": "WSL disk image", "s": 400, "k": "wsl", "o": 100,
                   "c": [{"n": "home", "s": 100}, {"n": "opt", "s": 50}, {"n": "empty space in the image", "s": 150, "k": "empty"}]})
        );
        assert!(img.get("f").is_none());
    }

    #[test]
    fn linux_bigger_than_the_image_is_capped_and_no_tree_leaves_the_file_node() {
        let mut t = windows_tree();
        let linux = json!({"n": "/", "s": 900, "c": [{"n": "home", "s": 900}]});
        assert!(graft_wsl(&mut t, "ext4.vhdx", Some(&linux)));
        // used = min(900, 400) = 400; no empty space; nothing is "other" (400 - 900 < 0)
        assert_eq!(t["c"][1]["c"][0], json!({"n": "WSL disk image", "s": 400, "k": "wsl", "c": [{"n": "home", "s": 900}]}));
        let mut t = windows_tree();
        assert!(graft_wsl(&mut t, "ext4.vhdx", None));
        assert_eq!(t["c"][1]["c"][0], json!({"n": "WSL disk image", "s": 400, "k": "wsl"}));
        assert!(!graft_wsl(&mut t, "other.vhdx", None));
    }

    #[test]
    fn system_folders_are_marked() {
        let mut t = windows_tree();
        mark_system(&mut t);
        assert_eq!(t["c"][0]["k"], json!("win"));
        assert!(t["c"][1].get("k").is_none());
    }
}
