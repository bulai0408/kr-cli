//! Taking slots back from commands whose kr is gone (ADR 0030).

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use jiff::Timestamp;
use kr_process::{Ending, Owner, RunningCommand, System, tree};
use serde::{Deserialize, Serialize};

use crate::{Holder, Pool, Resource, hold, read_holder};

/// How long a command nobody could end is left alone before the next try.
const RETRY: Duration = Duration::from_secs(10 * 60);
/// How long what was sent SIGKILL may take to go.
const AFTER_KILL: Duration = Duration::from_secs(1);

/// In the record of a slot whose command goes on without its kr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakingBack {
    /// When it was sent SIGTERM.
    pub since: Timestamp,
    /// It outlived SIGKILL: another user's process, as after sudo.
    #[serde(default)]
    pub failed: bool,
}

/// A slot taken back from its holder because it went over a limit (ADR 0030).
#[derive(Debug, Clone)]
pub struct Reclaimed {
    pub resource: Resource,
    pub slot: u32,
    pub holder: Holder,
    pub over: hold::Over,
    /// How many processes the tree had.
    pub processes: usize,
}

/// A command kr could not end. It keeps its slot.
#[derive(Debug, Clone)]
pub struct Unended {
    pub slot: u32,
    pub holder: Holder,
    pub over: hold::Over,
    pub retry_in: Duration,
}

/// Ends commands whose kr is gone once they are over the limits recorded with them, for one
/// waiter. Nothing in here waits: the waiter calls [`Self::step`] each time it looks for its
/// slot. When it goes, by a signal or with another slot, whoever waits next begins anew.
pub struct Orphans<'a> {
    pool: Pool,
    resource: Resource,
    system: &'a dyn System,
    grace: Duration,
    ending: Vec<Ended>,
}

/// One that is being ended. The lock keeps others from it.
struct Ended {
    slot: u32,
    file: File,
    holder: Holder,
    command: RunningCommand,
    over: hold::Over,
    processes: usize,
    ending: Ending,
    since: Timestamp,
    killed: Option<Timestamp>,
}

impl<'a> Orphans<'a> {
    /// `grace`: between SIGTERM and SIGKILL.
    pub fn new(pool: &Pool, resource: Resource, system: &'a dyn System, grace: Duration) -> Self {
        Self {
            pool: pool.clone(),
            resource,
            system,
            grace,
            ending: Vec::new(),
        }
    }

    /// Looks for commands over their limits and sends them SIGTERM. Also records the CPU
    /// progress of those it checks, since their kr no longer does. Records without limits
    /// (older kr) are left alone.
    pub fn check(&mut self, now: Timestamp) -> Result<()> {
        for slot in self.pool.slot_indexes(self.resource) {
            // Held by this very waiter, if it is one of those.
            if self.ending.iter().any(|e| e.slot == slot) {
                continue;
            }
            let path = self.pool.slot_path(self.resource, slot);
            if let Some(ended) = self.check_slot(slot, &path, now)? {
                self.ending.push(ended);
            }
        }
        Ok(())
    }

    fn check_slot(&self, slot: u32, path: &Path, now: Timestamp) -> Result<Option<Ended>> {
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(path) else {
            return Ok(None);
        };
        // A live kr watches its own command.
        if file.try_lock().is_err() {
            return Ok(None);
        }
        let Some(mut holder) = read_holder(path) else {
            return Ok(None);
        };
        let Some(command) = holder.command.clone() else {
            return Ok(None);
        };
        // What makes the slot count as held is what allows to end the command.
        if !command.runs_on(self.system) {
            // Clear it for older kr too, which can take another group for it.
            file.set_len(0)?;
            return Ok(None);
        }
        let Some(limits) = holder.limits.filter(|l| !l.is_off()) else {
            return Ok(None);
        };
        let failed = holder.taking_back.as_ref().filter(|t| t.failed);
        if failed.is_some_and(|t| since(now, t.since) < RETRY) {
            return Ok(None);
        }
        let owner = Owner::Record(&command);
        let last = holder.progress.as_ref().map(|p| &p.sample);
        let Some(tree) = tree(self.system, owner, last) else {
            return Ok(None); // the command is gone, so the slot is free
        };
        let sample = tree.sample.clone();
        let progress = hold::observe(holder.progress.as_ref(), sample, now, limits.min_cpu());
        let over = hold::check(&limits, holder.started, &progress, now);
        let taking_back = over.map(|_| TakingBack {
            since: now,
            failed: false,
        });
        if holder.progress.as_ref() != Some(&progress) || taking_back.is_some() {
            holder.progress = Some(progress);
            holder.taking_back = taking_back;
            write(&mut file, &holder)?;
        }
        let Some(over) = over else {
            return Ok(None);
        };
        let processes = tree.sample.pids.len();
        let ending = Ending::begin(self.system, owner, tree);
        Ok(Some(Ended {
            slot,
            file,
            holder,
            command,
            over,
            processes,
            ending,
            since: now,
            killed: None,
        }))
    }

    /// Goes on with those that are being ended: SIGKILL after the grace, and then either the
    /// slot is free or the command is left alone for a while. Returns what came to its end.
    /// A waiter calls it once more when it has what it waited for: that may be free because a
    /// command just ended.
    pub fn step(&mut self, now: Timestamp) -> Result<(Vec<Reclaimed>, Vec<Unended>)> {
        let (mut reclaimed, mut unended) = (Vec::new(), Vec::new());
        for mut e in std::mem::take(&mut self.ending) {
            let owner = Owner::Record(&e.command);
            let left = e.ending.look(self.system, owner);
            if !e.command.runs_on(self.system) {
                // As when its kr is there: once the command is gone, what is left of its tree
                // gets no more time, since others can have its device from now on.
                if left {
                    e.ending.kill(self.system, owner);
                }
                e.file.set_len(0)?;
                reclaimed.push(Reclaimed {
                    resource: self.resource,
                    slot: e.slot,
                    holder: e.holder,
                    over: e.over,
                    processes: e.processes,
                });
                continue;
            }
            if e.killed.is_some_and(|at| since(now, at) >= AFTER_KILL) {
                e.holder.taking_back = Some(TakingBack {
                    since: now,
                    failed: true,
                });
                write(&mut e.file, &e.holder)?;
                unended.push(Unended {
                    slot: e.slot,
                    holder: e.holder,
                    over: e.over,
                    retry_in: RETRY,
                });
                continue;
            }
            if e.killed.is_some() || since(now, e.since) >= self.grace {
                // Again each time: something may have been started meanwhile.
                e.ending.kill(self.system, owner);
                e.killed.get_or_insert(now);
            }
            self.ending.push(e);
        }
        Ok((reclaimed, unended))
    }
}

fn write(file: &mut File, holder: &Holder) -> Result<()> {
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&serde_json::to_vec(holder)?)?;
    Ok(())
}

fn since(now: Timestamp, then: Timestamp) -> Duration {
    Duration::try_from(now.duration_since(then)).unwrap_or_default()
}
