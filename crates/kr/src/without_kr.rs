//! Slots and devices that a command still has although its kr is gone: it was killed. Nobody ends
//! such a command but a person, so whoever waits for it is told (ADR 0036 §5).

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Mutex;

use anyhow::Result;
use kr_events::{Event, EventKind, RunId};
use kr_process::{Carrier, Looks};
use kr_resource::{Pool, Resource, Slot};
use serde_json::{Value, json};

use crate::{Ctx, Loaded};

/// What one look found. It can be wrong: see [`Looks`].
pub struct WithoutKr<'a> {
    pub hold_id: u64,
    pub task: String,
    /// "sim slot 1", or the name of a device.
    pub name: String,
    pub resource: Resource,
    /// What it is, for the event.
    pub fields: Value,
    /// Who has it. Takes a while, about 40 ms.
    pub carriers: Box<dyn Fn() -> Vec<Carrier> + 'a>,
}

/// The slots of `res` whose kr seems to be gone.
pub fn slots(pool: &Pool, res: Resource, capacity: u32) -> Result<Vec<WithoutKr<'_>>> {
    let holders = pool.status(res, capacity)?.holders.into_iter();
    let found = holders.filter_map(|held| {
        let hold_id = held.without_kr?;
        Some(WithoutKr {
            hold_id,
            task: held.holder?.task,
            name: format!("{res} slot {}", held.slot),
            resource: res,
            fields: json!({ "slot": held.slot }),
            carriers: Box::new(move || pool.carriers(res, held.slot, hold_id)),
        })
    });
    Ok(found.collect())
}

/// Those this kr has told about: several of its lanes can wait for the same one.
static TOLD: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

/// Looks again and again while a task waits, and says once of each hold that its kr is gone.
#[derive(Default)]
pub struct Watch(Looks);

impl Watch {
    pub fn look(
        &mut self,
        ctx: &Ctx,
        loaded: &Loaded,
        run_id: RunId,
        task: &str,
        found: Vec<WithoutKr<'_>>,
    ) -> Result<()> {
        let certain = self.0.again(found.iter().map(|f| f.hold_id).collect());
        for one in found.iter().filter(|f| certain.contains(&f.hold_id)) {
            if TOLD.lock().unwrap().insert(one.hold_id) {
                let carriers = (one.carriers)();
                let programs: BTreeSet<&str> = carriers.iter().map(Carrier::name).collect();
                tell(ctx, one, &programs);
                loaded.events().append(&Event::now(
                    run_id,
                    loaded.project(),
                    EventKind::SlotOrphaned,
                    fields(one, &programs, task),
                ))?;
            }
        }
        Ok(())
    }
}

fn fields(one: &WithoutKr<'_>, programs: &BTreeSet<&str>, waiter: &str) -> Value {
    let mut fields = one.fields.clone();
    fields["resource"] = json!(one.resource);
    fields["hold_id"] = json!(one.hold_id);
    fields["task"] = json!(one.task);
    fields["programs"] = json!(programs);
    fields["waiter"] = json!(waiter);
    fields
}

/// Without process IDs: an agent may read this much later, when they are somebody else's.
fn tell(ctx: &Ctx, one: &WithoutKr<'_>, programs: &BTreeSet<&str>) {
    let next = next_step(one.resource, programs);
    let text = match ctx.json {
        true => json!({ "without_kr": {
            "what": one.name, "task": one.task, "next": next,
        }})
        .to_string(),
        false => format!(
            "{}: the kr of `{}` is gone, so nobody gets its result, but its command still runs\n{next}",
            one.name, one.task
        ),
    };
    // Not `eprintln!`: it panics when stderr is gone.
    let _ = writeln!(std::io::stderr(), "{text}");
}

fn next_step(resource: Resource, programs: &BTreeSet<&str>) -> String {
    let programs: Vec<&str> = programs.iter().copied().collect();
    match resource {
        // `kr queue` does not list real devices.
        Resource::Device if programs.is_empty() => {
            "wait until it ends; the system does not say which programs that are".to_owned()
        }
        Resource::Device => format!("wait until it ends, or end it: {}", programs.join(", ")),
        res => format!("to see what it is and how to end it: kr queue {res}"),
    }
}

/// Records that the kr that had `slot` before did not give it back.
pub fn record_left(loaded: &Loaded, run_id: RunId, slot: &Slot) -> Result<()> {
    let Some(left) = slot.left() else {
        return Ok(());
    };
    loaded.events().append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::SlotLeft,
        json!({
            "resource": slot.resource(), "slot": slot.index(), "hold_id": left.hold_id,
            "project": left.project, "task": left.task, "pid": left.pid,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_to_do_about_a_real_device_does_not_depend_on_kr_queue() {
        let next = |programs: &[&'static str]| {
            next_step(Resource::Device, &programs.iter().copied().collect())
        };
        assert_eq!(
            next(&["xcodebuild", "sh"]),
            "wait until it ends, or end it: sh, xcodebuild"
        );
        assert!(next(&[]).ends_with("the system does not say which programs that are"));
    }
}
