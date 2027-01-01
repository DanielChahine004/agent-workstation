//! The index of what the user asked holds small rows only: reading 400 MB of made-up transcripts must not leave them in memory.
//! Alone in its test binary, so that no other test's memory is counted.
#![cfg(target_os = "linux")]

mod common;

use job::web::asked::Index;
use serde_json::json;
use std::io::Write;

const FILES: usize = 200;
const FILE_BYTES: usize = 2 << 20;
/// Resident memory the built index and its snapshot may add: a twentieth of what was read. The rows themselves are 200 x (a
/// question and an answer of some 100 bytes); the rest is room for the allocator.
const BOUND_KB: u64 = 20 * 1024;

fn resident_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    s.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap().trim().trim_end_matches("kB").trim().parse().unwrap()
}

#[test]
fn reading_200_transcripts_of_2_mb_keeps_resident_growth_under_20_mb() {
    let d = common::tmp("asked_mem");
    let dir = d.join("a/projects/-made-up");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let t = jiff::Timestamp::from_second(now as i64 - 100).unwrap().to_string();
    // one question, then tool results (the bulk of a real transcript) of 64 KB each, then the answer
    let bulk = format!("{}\n", json!({"type": "user", "uuid": "r", "timestamp": t, "message": {"content": [{"type": "tool_result", "tool_use_id": "x", "content": "y".repeat(64 << 10)}]}}));
    for i in 0..FILES {
        let mut f = std::fs::File::create(dir.join(format!("s{i}.jsonl"))).unwrap();
        writeln!(f, "{}", json!({"type": "user", "uuid": "u", "timestamp": t, "origin": {"kind": "human"}, "message": {"content": format!("question {i}")}})).unwrap();
        for _ in 0..FILE_BYTES / bulk.len() + 1 {
            f.write_all(bulk.as_bytes()).unwrap();
        }
        writeln!(f, "{}", json!({"type": "assistant", "timestamp": t, "message": {"id": "m", "stop_reason": "end_turn", "content": [{"type": "text", "text": format!("answer {i}")}]}})).unwrap();
    }
    let before = resident_kb();
    let mut index = Index::new(vec![d.join("a")]);
    let snap = index.refresh(now);
    let grown = resident_kb().saturating_sub(before);
    assert_eq!(snap.len(), FILES);
    assert!(index.bytes_read >= (FILES * FILE_BYTES) as u64);
    println!("resident growth {grown} kB for {} MB read", index.bytes_read >> 20);
    assert!(grown < BOUND_KB, "resident memory grew by {grown} kB, bound {BOUND_KB} kB");
}
