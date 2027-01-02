//! The wait for named slots (`job run --slot`): first come, first served, in the job's runner and before the memory wait,
//! so a waiting job reserves nothing. What a job holds is on its record and counts only while the job is live, so a slot is
//! free once its job ended in any state, or was found gone (`control::reconcile`), with no lock file to clear.

use super::backend::Backend;
use crate::core::record::JobRecord;
use crate::core::slots::{SlotIndex, SlotName, Slots};
use super::jobscan::runner_jobs;
use crate::core::state::State;
use crate::core::{when, Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

/// The names `--slot` asked for.
pub const ASK_KEY: &str = "slot_ask";
/// The slots the job holds: `[{"name": .., "index": ..}]`.
pub const HELD_KEY: &str = "slot_held";
/// Why the job still waits: `build slot, used by ID (why), ..`.
pub const WAIT_KEY: &str = "slot_wait";
/// When the job took its slots; the queue watch reckons from it how long a waiting job has held one.
pub const HELD_AT_KEY: &str = "slot_held_at";
/// When the job joined the queue: its place in line.
pub const QUEUED_KEY: &str = "slot_queued_at";

/// One slot a job holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub name: SlotName,
    pub index: SlotIndex,
}

#[derive(Debug, PartialEq)]
pub enum Turn {
    Take(Vec<Claim>),
    Wait(String),
}

fn bad(j: &JobRecord, key: &str) -> Error {
    Error::Record(format!("{}: `{key}` is not what this build writes", j.id()))
}

/// The names a record asks for; empty without `--slot`.
pub fn asked(j: &JobRecord) -> Result<Vec<SlotName>> {
    match j.get(ASK_KEY) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(v) => v.as_array().ok_or_else(|| bad(j, ASK_KEY))?.iter().map(|n| SlotName::parse(n.as_str().ok_or_else(|| bad(j, ASK_KEY))?)).collect(),
    }
}

/// The slots a record holds.
pub fn held(j: &JobRecord) -> Result<Vec<Claim>> {
    let Some(v) = j.get(HELD_KEY).filter(|v| !v.is_null()) else { return Ok(vec![]) };
    v.as_array()
        .ok_or_else(|| bad(j, HELD_KEY))?
        .iter()
        .map(|c| {
            let name = SlotName::parse(c["name"].as_str().ok_or_else(|| bad(j, HELD_KEY))?)?;
            // fallback: an ill-typed index is refused, naming the record
            let index = c["index"].as_u64().and_then(|i| u32::try_from(i).ok()).ok_or_else(|| bad(j, HELD_KEY))?;
            Ok(Claim { name, index: SlotIndex(index) })
        })
        .collect()
}

/// The refusal of a name the config does not have, naming those it has.
pub fn unknown(name: &str, slots: &Slots) -> String {
    let have = if slots.is_empty() {
        "the config has no [slots]".to_string()
    } else {
        format!("the config's slots are: {}", slots.keys().map(SlotName::as_str).collect::<Vec<_>>().join(", "))
    };
    format!("no slot named {name:?}; {have}")
}

fn label(j: &JobRecord) -> String {
    format!("{} ({})", j.id(), super::reason::clip(&crate::cli::held::purpose(j), 40))
}

/// May `me`, which has its place in line, take all its slots now? `jobs` are all records. A name is taken only while it has
/// more free slots than older waiters that want it; all names at once, so two jobs never hold half of what each needs.
pub fn decide(me: &JobRecord, jobs: &[JobRecord], slots: &Slots) -> Result<Turn> {
    let place = |j: &JobRecord| (j.f64(QUEUED_KEY), j.id().to_string());
    let (my_at, my_id) = place(me);
    let my_at = my_at.ok_or_else(|| bad(me, QUEUED_KEY))?;
    let mut claims = vec![];
    for name in asked(me)? {
        let def = slots.get(&name).ok_or_else(|| Error::Config(unknown(name.as_str(), slots)))?;
        let (mut taken, mut holders, mut ahead) = (vec![], vec![], vec![]);
        for j in jobs.iter().filter(|j| j.id() != me.id() && j.is_live()) {
            let of_name: Vec<SlotIndex> = held(j)?.into_iter().filter(|c| c.name == name).map(|c| c.index).collect();
            if !of_name.is_empty() {
                taken.extend(of_name);
                holders.push(label(j));
            } else if matches!(j.state(), "starting" | "waiting") && held(j)?.is_empty() && asked(j)?.contains(&name) {
                // a waiter that is paused or waits for disk space keeps its place but holds no one back
                if j.contains("disk_wait") {
                    continue;
                }
                if let (Some(at), id) = place(j) {
                    if at.total_cmp(&my_at).then(id.cmp(&my_id)).is_lt() {
                        ahead.push(label(j));
                    }
                }
            }
        }
        let free: Vec<SlotIndex> = (0..def.count).map(SlotIndex).filter(|i| !taken.contains(i)).collect();
        if free.len() <= ahead.len() {
            return Ok(Turn::Wait(if holders.is_empty() {
                format!("{name} slot, after {}, which came first", ahead.join(", "))
            } else {
                format!("{name} slot, used by {}", holders.join(", "))
            }));
        }
        claims.push(Claim { name, index: free[0] });
    }
    Ok(Turn::Take(claims))
}

/// Wait (state `waiting`, the reason in `slot_wait`) until the job holds its slots. None: a stop arrived.
pub fn wait_for_slots(state: &State, be: &dyn Backend, id: &str, slots: &Slots, stopped: &dyn Fn() -> bool, pause: Duration) -> Result<Option<Vec<Claim>>> {
    loop {
        if stopped() {
            return Ok(None);
        }
        let mut jobs = runner_jobs(state, None)?.jobs;
        super::control::reconcile(state, be, &mut jobs)?;
        {
            let g = state.lock_db()?;
            let jobs = runner_jobs(state, None)?.jobs;
            let mut me = state.read_job(id)?;
            // a runner that moved to an updated binary while it waited for memory asks again for what it holds
            let mine = held(&me)?;
            if !mine.is_empty() {
                return Ok(Some(mine));
            }
            let before = me.to_text();
            if me.f64(QUEUED_KEY).is_none() {
                me.set(QUEUED_KEY, when::now());
            }
            let turn = if me.state() == "paused" { None } else { Some(decide(&me, &jobs, slots)?) };
            match turn {
                Some(Turn::Take(claims)) => {
                    me.remove(WAIT_KEY);
                    me.set(HELD_AT_KEY, when::now());
                    me.set(HELD_KEY, claims.iter().map(|c| json!({"name": c.name.as_str(), "index": c.index.0})).collect::<Vec<_>>());
                    state.write_job(&g, &mut me)?;
                    return Ok(Some(claims));
                }
                Some(Turn::Wait(why)) => {
                    me.set("state", "waiting");
                    me.set(WAIT_KEY, why);
                }
                None => {}
            }
            if me.to_text() != before {
                state.write_job(&g, &mut me)?;
            }
        }
        std::thread::sleep(pause);
    }
}

/// The command's slot variables: those of the job it was submitted from are dropped, its own set.
pub fn set_env(slots: &Slots, claims: &[Claim], env: &mut HashMap<String, String>) -> Result<()> {
    env.retain(|k, _| !k.starts_with("JOB_SLOT_"));
    for c in claims {
        let var = c.name.env_var();
        let def = slots.get(&c.name).ok_or_else(|| Error::Config(unknown(c.name.as_str(), slots)))?;
        env.insert(var.clone(), c.index.0.to_string());
        if !def.paths.is_empty() {
            let p = def.paths.get(c.index.0 as usize).ok_or_else(|| Error::Config(format!("slot {} has no folder number {}", c.name, c.index.0)))?;
            env.insert(format!("{var}_PATH"), p.to_str().ok_or_else(|| Error::Config(format!("slot {}: {} is not UTF-8", c.name, p.display())))?.to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::slots::SlotDef;

    fn job(v: Value) -> JobRecord {
        JobRecord::from_value(v).unwrap()
    }

    fn two() -> Slots {
        [(SlotName::parse("build").unwrap(), SlotDef { count: 2, paths: vec![] })].into()
    }

    fn waiter(id: &str, state: &str, at: f64) -> JobRecord {
        job(json!({"id": id, "state": state, "why": id, "slot_ask": ["build"], "slot_queued_at": at}))
    }

    fn holder(id: &str, state: &str, index: u32) -> JobRecord {
        job(json!({"id": id, "state": state, "why": id, "slot_ask": ["build"], "slot_held": [{"name": "build", "index": index}]}))
    }

    #[test]
    fn a_job_that_already_holds_its_slot_keeps_it_when_it_asks_again() {
        // a runner that moved to an updated binary asks again; an older waiter, paused when the slot was taken, has come back
        let s = State::new(crate::core::testutil::scratch("slots_again").join("state"));
        s.ensure_dirs().unwrap();
        let mut me = job(json!({"id": "1217-120000-aa02", "state": "waiting", "why": "me", "slot_ask": ["build"], "slot_queued_at": 2.0, "slot_held": [{"name": "build", "index": 1}]}));
        let mut other = holder("1217-120000-aa03", "running", 0);
        let mut older = waiter("1217-120000-aa01", "waiting", 1.0);
        for r in [&mut me, &mut other, &mut older] {
            r.set("submitted", when::now()); // young: no look counts it as lost
            s.write_job(&s.lock_db().unwrap(), r).unwrap();
        }
        let looks = std::cell::Cell::new(0);
        let stopped = || {
            looks.set(looks.get() + 1);
            looks.get() > 3
        };
        let claims = wait_for_slots(&s, &crate::run::fake::Fake::new(), me.id(), &two(), &stopped, Duration::from_millis(1)).unwrap();
        assert_eq!(claims, Some(vec![Claim { name: SlotName::parse("build").unwrap(), index: SlotIndex(1) }]));
    }

    #[test]
    fn a_free_slot_goes_to_the_oldest_waiter_and_an_ended_job_holds_none() {
        let jobs = [holder("h", "paused", 0), holder("gone", "lost", 1), waiter("old", "waiting", 1.0), waiter("new", "waiting", 2.0)];
        let claim = |i| Turn::Take(vec![Claim { name: SlotName::parse("build").unwrap(), index: SlotIndex(i) }]);
        assert_eq!(decide(&jobs[2], &jobs, &two()).unwrap(), claim(1));
        assert_eq!(decide(&jobs[3], &jobs, &two()).unwrap(), Turn::Wait("build slot, used by h (h)".into()));
        // a paused waiter holds no one back
        let jobs = [holder("h", "running", 0), waiter("old", "paused", 1.0), waiter("new", "waiting", 2.0)];
        assert_eq!(decide(&jobs[2], &jobs, &two()).unwrap(), claim(1));
    }
}
