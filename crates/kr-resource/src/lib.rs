//! Resource layer (ADR 0004): named resources with a capacity, one lock file per slot,
//! and a first-come-first-served queue shared by every project on the machine.
//!
//! Layout under the pool root (`<state dir>/resources`):
//!
//! ```text
//! <resource>/slot-<N>.lock       held with File::try_lock; its content means nothing
//!                                (kr 0.1.9 and older kept the record here)
//! <resource>/slot-<N>.json       the holder record of whoever has that lock
//! <resource>/queue/<ns>-<pid>-<seq>.json  one ticket per waiter, locked by its owner
//! <resource>/aside/<same name>.json       a waiter that needs more than a slot, e.g. a
//!                                         pool device, and cannot get that now
//! <resource>/aside/<same name>.idle       the same, held up by the load or the old lock
//! ```
//!
//! Records and tickets are replaced as a whole, by a rename, so a reader finds a whole one
//! or none (#150). A held slot without a record is changing hands right now: its holder
//! writes the record before it starts anything, and removes it when it is done. (After a
//! killed kr, the old record is there for that moment instead.) Only whoever has the lock
//! writes or removes the record. A record or ticket that is there but cannot be read is an
//! error, never "none". Damaged content is one too while somebody has the lock; otherwise it
//! is what a power failure left, and counts as none ([`read_left`]).
//!
//! So a ticket's path can get another file while somebody has the old one open. Whoever
//! judges, replaces or removes the ticket of another waiter goes through [`find_ticket`],
//! which locks the file that is at the path.
//!
//! A waiter in `aside` holds nothing and nobody waits behind it for a slot (ADR 0034).
//! Its ticket moves back under the same name, so to the same place, once one of the
//! things it wants is free and no earlier waiter claims it ([`Ticket::pick`]).
//!
//! Locks are released by the OS when a process exits or crashes, so there is no
//! stale-lock detection by age. A ticket nobody holds a lock on belongs to a waiter
//! that is gone. If that waiter named its worktree and was alive less than
//! [`RESERVATION`] ago, the ticket stays as a reservation: it is not a waiter, so it
//! never holds anyone back, but the same task from the same worktree takes it over
//! and so gets its place back (ADR 0027). Otherwise the ticket is removed. A waiter
//! touches its ticket on every poll, so the file's modification time says when it
//! was last alive.
//!
//! The command kr runs under a slot gets its own process group, recorded in the holder
//! record. If kr is killed, the lock goes away but the record stays; the slot counts as
//! held ("orphan") while any process of that group is alive, so killing kr never lets
//! two heavy jobs run at once. The record also has the limits of the hold and
//! the command's last CPU progress, so a stuck or overlong hold is taken back, by its kr
//! or, when that kr is gone, by a waiter ([`hold`], ADR 0030).

pub mod hold;
pub mod legacy;
mod step;

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use step::Step;

/// A kind of work that has to wait its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    /// Heavy builds: app builds, build-for-testing.
    Build,
    /// Running simulators.
    Sim,
    /// Light single-module tests.
    Light,
    /// A real device, capacity 1. Each device has a pool of its own ([`Pool::device`]),
    /// so it is not in [`Resource::ALL`].
    Device,
}

impl Resource {
    pub const ALL: [Resource; 3] = [Resource::Build, Resource::Sim, Resource::Light];

    pub fn as_str(self) -> &'static str {
        match self {
            Resource::Build => "build",
            Resource::Sim => "sim",
            Resource::Light => "light",
            Resource::Device => "device",
        }
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Resource {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Resource::ALL
            .into_iter()
            .find(|r| r.as_str() == s)
            .with_context(|| format!("unknown resource `{s}`; use build, sim or light"))
    }
}

/// Who holds or waits for a slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub project: Option<String>,
    pub task: String,
    /// The kr process.
    pub pid: u32,
    /// The command kr runs while holding the slot. It leads its own process group,
    /// so this is also the group ID.
    pub child_pid: Option<u32>,
    /// When the command's leader started ([`hold::start_time`]), so that a record left
    /// behind is never taken for a later group that got the same ID. Missing in
    /// records of older kr versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_started: Option<u64>,
    /// When the slot was taken, or for a waiter, when it joined the queue.
    pub started: Timestamp,
    /// Where the request came from. With `task`, it names a waiter's reservation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    /// When kr takes the slot back from this holder (ADR 0030). Missing in records of
    /// older kr versions, whose orphans are never reclaimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<hold::Limits>,
    /// The last CPU progress of the command's process tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<hold::Progress>,
    /// What a waiter needs besides the slot. Never in a slot record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wants: Option<Wants>,
}

/// One of several exclusive things a waiter needs together with its slot (ADR 0034). For
/// `sim`, the pool devices that would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wants {
    /// IDs, the preferred first.
    pub any_of: Vec<String>,
    /// The device kind, for `kr queue`.
    pub kind: String,
    /// The name of the device if only that one will do, for `kr queue`.
    pub only: Option<String>,
}

/// How long the place of a waiter that went away stays reserved for its return.
pub const RESERVATION: Duration = Duration::from_secs(10 * 60);

/// Tickets this process has created, for unique ticket names.
static TICKETS: AtomicU64 = AtomicU64::new(0);

/// All resources of one machine.
#[derive(Debug, Clone)]
pub struct Pool {
    root: PathBuf,
}

impl Pool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The pool of one real device, by its UDID: `<root>/devices/<udid>/device/…`.
    pub fn device(&self, udid: &str) -> Pool {
        let name: String = udid
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Pool::new(self.root.join("devices").join(name))
    }

    fn dir(&self, res: Resource) -> PathBuf {
        self.root.join(res.as_str())
    }

    fn slot_path(&self, res: Resource, index: u32) -> PathBuf {
        self.dir(res).join(format!("slot-{index}.lock"))
    }

    fn record_path(&self, res: Resource, index: u32) -> PathBuf {
        self.dir(res).join(format!("slot-{index}.json"))
    }

    fn queue_dir(&self, res: Resource) -> PathBuf {
        self.dir(res).join("queue")
    }

    fn aside_dir(&self, res: Resource) -> PathBuf {
        self.dir(res).join("aside")
    }

    /// Takes any free slot, ignoring the queue. Callers that wait use [`Ticket`].
    pub fn try_acquire(
        &self,
        res: Resource,
        capacity: u32,
        holder: &Holder,
    ) -> Result<Option<Slot>> {
        std::fs::create_dir_all(self.dir(res))?;
        for index in 1..=capacity {
            let path = self.slot_path(res, index);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("failed to open {}", path.display()))?;
            let record = self.record_path(res, index);
            match file.try_lock() {
                Ok(()) if orphan_alive(&record)? => continue,
                Ok(()) => {
                    let slot = Slot {
                        resource: res,
                        index,
                        _lock: file,
                        record,
                        holder: Holder {
                            started: Timestamp::now(),
                            wants: None,
                            ..holder.clone()
                        },
                    };
                    slot.write_holder()?;
                    return Ok(Some(slot));
                }
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("failed to lock {}", path.display()));
                }
            }
        }
        Ok(None)
    }

    /// Takes over this waiter's reservation if it has one, else joins the end of the
    /// queue for `res`.
    pub fn enqueue(&self, res: Resource, holder: &Holder) -> Result<Ticket> {
        let queue = self.queue_dir(res);
        std::fs::create_dir_all(&queue)?;
        if let Some(ticket) = self.resume(res, holder)? {
            return Ok(ticket);
        }
        let ns = Timestamp::now().as_nanosecond();
        // The clock has microsecond resolution on macOS: lanes of one process can join
        // in the same tick, so a per-process sequence number keeps their names apart.
        let seq = TICKETS.fetch_add(1, Ordering::Relaxed);
        let name = format!("{ns:020}-{}-{seq}.json", std::process::id());
        let path = queue.join(name);
        let file = write_ticket(&path, holder)?;
        Ok(Ticket {
            pool: self.clone(),
            resource: res,
            path,
            holder: holder.clone(),
            file,
            resumed: false,
            reserve: false,
        })
    }

    /// The reservation left by the same task from the same worktree, locked and
    /// replaced by this waiter's ticket. It keeps its name, so its place. It may be in
    /// `aside` ([`Ticket::rejoin`]).
    fn resume(&self, res: Resource, holder: &Holder) -> Result<Option<Ticket>> {
        if holder.worktree.is_none() {
            return Ok(None);
        }
        let aside = ticket_paths(&self.aside_dir(res))?;
        for path in ticket_paths(&self.queue_dir(res))?.into_iter().chain(aside) {
            // In use: a live waiter, or someone checking this ticket right now.
            let Found::Left(old) = find_ticket(&path)? else {
                continue;
            };
            let Some(reserved) = reservation(&path)? else {
                continue;
            };
            if (&reserved.task, &reserved.worktree) != (&holder.task, &holder.worktree) {
                continue;
            }
            let holder = Holder {
                started: reserved.started,
                ..holder.clone()
            };
            // `old` stays locked until the new ticket is in its place.
            let file = write_ticket(&path, &holder)?;
            drop(old);
            return Ok(Some(Ticket {
                pool: self.clone(),
                resource: res,
                path,
                holder,
                file,
                resumed: true,
                reserve: false,
            }));
        }
        Ok(None)
    }

    /// True if someone holds slot `index` of `res`, or an orphaned command still runs in it.
    pub fn is_held(&self, res: Resource, index: u32) -> Result<bool> {
        Ok(self.slot_state(res, index)? != SlotState::Free)
    }

    fn slot_state(&self, res: Resource, index: u32) -> Result<SlotState> {
        let path = self.slot_path(res, index);
        let Some(file) = there(File::open(&path), &path)? else {
            return Ok(SlotState::Free);
        };
        // Shared, so that those looking at the same time do not take each other for a holder.
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => Ok(SlotState::Held),
            Err(TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("failed to check {}", path.display()))
            }
            Ok(()) if orphan_alive(&self.record_path(res, index))? => Ok(SlotState::Orphan),
            Ok(()) => Ok(SlotState::Free),
        }
    }

    /// The holder record of slot `index`. `None` while the slot is free or changes hands.
    pub fn holder(&self, res: Resource, index: u32) -> Result<Option<Holder>> {
        read_holder(&self.record_path(res, index))
    }

    /// Indexes of the slot files of `res`, in order.
    fn slot_indexes(&self, res: Resource) -> Result<Vec<u32>> {
        let mut indexes: Vec<u32> = list(&self.dir(res))?
            .iter()
            .filter_map(|path| {
                path.file_name()?
                    .to_str()?
                    .strip_prefix("slot-")?
                    .strip_suffix(".lock")?
                    .parse()
                    .ok()
            })
            .collect();
        indexes.sort_unstable();
        Ok(indexes)
    }

    /// Current holders and waiters. Removes tickets of dead waiters.
    pub fn status(&self, res: Resource, capacity: u32) -> Result<Status> {
        let mut holders = Vec::new();
        for index in self.slot_indexes(res)? {
            let state = self.slot_state(res, index)?;
            if state != SlotState::Free {
                holders.push(HeldSlot {
                    slot: index,
                    holder: self.holder(res, index)?,
                    orphan: state == SlotState::Orphan,
                });
            }
        }
        Ok(Status {
            resource: res,
            capacity,
            holders,
            waiters: self.waiters(res)?,
        })
    }

    /// Takes slots of `res` back from orphaned commands (kr is gone, the command still
    /// runs) that went over the limits recorded with them (ADR 0030), and ends those
    /// commands. Also records the CPU progress of the orphans it checks, since their kr
    /// no longer does. Records without limits (older kr) are left alone.
    pub fn reclaim_orphans(
        &self,
        res: Resource,
        probe: &dyn hold::Probe,
        grace: Duration,
    ) -> Result<Vec<Reclaimed>> {
        let mut reclaimed = Vec::new();
        for index in self.slot_indexes(res)? {
            let record = self.record_path(res, index);
            if !record.exists() {
                continue; // free; not even locked for a look, or it would seem held
            }
            let Ok(file) = File::open(self.slot_path(res, index)) else {
                continue;
            };
            // A live kr watches its own command.
            if file.try_lock().is_err() {
                continue;
            }
            let Some(mut holder) = read_left(&record)? else {
                // Damaged. Cleared, or whoever sees the lock taken for a look stumbles on it.
                let _ = std::fs::remove_file(&record);
                continue;
            };
            let pgid = match recorded_command(&holder) {
                Recorded::Same(pgid) => pgid,
                Recorded::Reused => {
                    // Left by a kr that was killed; clear it, so the slot is free.
                    std::fs::remove_file(&record)?;
                    continue;
                }
                // Only a group kr can prove it started is ever ended.
                Recorded::Gone | Recorded::Unproven(_) => continue,
            };
            let Some(limits) = holder.limits.filter(|l| !l.is_off()) else {
                continue;
            };
            let last = holder.progress.as_ref().map(|p| &p.sample);
            let Some(sample) = probe.sample(pgid, last) else {
                continue; // the command is gone, so the slot is free
            };
            let now = Timestamp::now();
            let progress = hold::observe(holder.progress.as_ref(), sample, now, limits.min_cpu());
            if holder.progress.as_ref() != Some(&progress) {
                holder.progress = Some(progress.clone());
                write_record(&record, &holder)?;
            }
            let Some(over) = hold::check(&limits, holder.started, &progress, now) else {
                continue;
            };
            hold::end_tree(probe, pgid, &progress.sample, grace);
            reclaimed.push(Reclaimed {
                resource: res,
                slot: index,
                processes: progress.sample.pids.len(),
                holder,
                over,
            });
        }
        Ok(reclaimed)
    }

    /// Live waiters in queue order. Removes tickets of waiters that are gone, unless
    /// they are still reservations.
    fn waiters(&self, res: Resource) -> Result<Vec<Waiter>> {
        live_waiters(ticket_paths(&self.queue_dir(res))?)
    }

    /// The waiters whose turn came while none of the things they want was free, in queue
    /// order. They are not in [`Status::waiters`]: nobody waits behind them.
    pub fn aside(&self, res: Resource) -> Result<Vec<Waiter>> {
        let mut waiters = live_waiters(ticket_paths(&self.aside_dir(res))?)?;
        waiters.retain(|w| w.path.extension().is_some_and(|x| x == "json"));
        Ok(waiters)
    }

    /// Whether somebody waits who could go on if one more slot were given back together with
    /// `thing`. `coming`: the things that are being given back already, each with a slot.
    pub fn is_wanted(
        &self,
        res: Resource,
        capacity: u32,
        thing: &str,
        coming: &[String],
        is_free: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        // As in `claimants`: a ticket can move meanwhile.
        let status = self.status(res, capacity)?;
        let mut waiters = status.waiters;
        waiters.extend(self.aside(res)?);
        waiters.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        waiters.dedup_by(|a, b| a.path.file_name() == b.path.file_name());
        let waiters: Vec<&Holder> = waiters.iter().map(|w| &w.holder).collect();
        let wanted = waiters.iter().filter_map(|w| w.wants.as_ref());
        let wanted = wanted.flat_map(|w| &w.any_of).map(String::as_str);
        let free = wanted.filter(|t| *t != thing && is_free(t));
        let free: BTreeSet<&str> = free.chain(coming.iter().map(String::as_str)).collect();
        // Those that are coming still count as held.
        let slots = (capacity as usize + coming.len()).saturating_sub(status.holders.len());
        Ok(would_help(&waiters, slots, &free, thing))
    }

    /// Every live waiter that claims something it wants, in queue order.
    fn claimants(&self, res: Resource) -> Result<Vec<Waiter>> {
        // A ticket can move between the directories meanwhile. Reading `queue` first
        // and again last misses neither direction.
        let mut waiters = self.waiters(res)?;
        waiters.extend(self.aside(res)?);
        waiters.extend(self.waiters(res)?);
        waiters.retain(|w| w.holder.wants.is_some());
        waiters.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        waiters.dedup_by(|a, b| a.path.file_name() == b.path.file_name());
        Ok(waiters)
    }
}

/// Ticket files in `dir`, in queue order.
fn ticket_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = list(dir)?;
    paths.retain(|p| p.extension().is_some_and(|x| x == "json" || x == "idle"));
    paths.sort();
    Ok(paths)
}

/// What [`find_ticket`] found at a ticket's path.
enum Found {
    /// The waiter took its ticket away.
    Nothing,
    /// The ticket of a live waiter, or one that somebody else is looking at.
    InUse,
    /// A ticket whose waiter is gone, locked. Until this is dropped, nobody else moves,
    /// replaces or removes what is at the path.
    Left(File),
}

/// Looks at the ticket at `path`. A waiter that takes its place back puts another file
/// there, so the file that was opened may no longer be the ticket once it is locked. Then
/// this looks again. Passing over it would leave out a waiter that is alive, and a later
/// one would go first.
fn find_ticket(path: &Path) -> Result<Found> {
    loop {
        let Some(file) = there(File::open(path), path)? else {
            return Ok(Found::Nothing);
        };
        step::at(Step::TicketOpened);
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Found::InUse),
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("failed to check {}", path.display()));
            }
        }
        let Some(at_path) = there(std::fs::metadata(path), path)? else {
            return Ok(Found::Nothing);
        };
        let locked = file.metadata()?;
        if (at_path.dev(), at_path.ino()) == (locked.dev(), locked.ino()) {
            return Ok(Found::Left(file));
        }
    }
}

/// The waiters behind `paths` that are alive. Removes the tickets of the others, unless
/// they are still reservations.
fn live_waiters(paths: Vec<PathBuf>) -> Result<Vec<Waiter>> {
    let mut waiters = Vec::new();
    for path in paths {
        match find_ticket(&path)? {
            Found::Nothing => {} // just left the queue
            Found::InUse => {
                if let Some(holder) = read_holder(&path)? {
                    waiters.push(Waiter { path, holder });
                }
            }
            Found::Left(_locked) => {
                if reservation(&path)?.is_none() {
                    step::at(Step::TicketExpired);
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    Ok(waiters)
}

/// Gives each waiter, first come first served, one of the `free` things it wants. A
/// waiter with a choice leaves the things alone that a later waiter needs and can get
/// nowhere else.
fn assign(wants: &[&[String]], free: &BTreeSet<&str>) -> Vec<Option<String>> {
    let mut given = BTreeSet::new();
    let mut out = Vec::new();
    for (i, any_of) in wants.iter().enumerate() {
        let only_choice_later = |thing: &str| {
            wants[i + 1..]
                .iter()
                .filter(|w| matches!(w, [only] if only == thing))
                .count()
        };
        let pick = any_of
            .iter()
            .map(String::as_str)
            .filter(|t| free.contains(t) && !given.contains(t))
            .min_by_key(|t| only_choice_later(t));
        given.extend(pick);
        out.push(pick.map(str::to_owned));
    }
    out
}

/// Whether one more slot together with `thing` would let one more of the `waiters`, in queue
/// order, go on than the `slots` and the `free` things do.
fn would_help(waiters: &[&Holder], slots: usize, free: &BTreeSet<&str>, thing: &str) -> bool {
    let wants: Vec<&[String]> = waiters
        .iter()
        .map(|w| w.wants.as_ref().map_or(&[][..], |w| w.any_of.as_slice()))
        .collect();
    let go_on = |slots: usize, free: &BTreeSet<&str>| {
        let given = assign(&wants, free);
        let ready = waiters.iter().zip(&given);
        let ready = ready.filter(|(w, given)| w.wants.is_none() || given.is_some());
        ready.count().min(slots)
    };
    let mut more = free.clone();
    more.insert(thing);
    go_on(slots + 1, &more) > go_on(slots, free)
}

/// What a waiter that wants something besides a slot finds ([`Ticket::turn`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    /// A slot is free for it, and so is this, one of the things it wants.
    Take(String),
    /// A slot is free for it, but nothing it wants is to be had.
    NothingFree,
    NotYet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Held,
    Orphan,
}

/// The waiter that the ticket at `path`, [`Found::Left`], is reserved for, if its
/// reservation still runs.
fn reservation(path: &Path) -> Result<Option<Holder>> {
    let Some(ticket) = there(std::fs::metadata(path), path)? else {
        return Ok(None);
    };
    let gone_for = SystemTime::now().duration_since(ticket.modified()?);
    if gone_for.unwrap_or_default() >= RESERVATION {
        return Ok(None);
    }
    Ok(read_left(path)?.filter(|h| h.worktree.is_some()))
}

/// Replaces the holder record at `path`. Only for whoever has the lock of its slot.
fn write_record(path: &Path, holder: &Holder) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(holder)?)
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("failed to write {}", path.display()))
}

/// Puts a ticket for `holder` at `path` and returns it locked. It is locked before it
/// becomes visible, so nobody mistakes it for the ticket of a dead waiter.
fn write_ticket(path: &Path, holder: &Holder) -> Result<File> {
    let name = path.file_name().context("a ticket has a name")?;
    let tmp = path.with_file_name(format!(".{}.tmp", name.display()));
    let mut file = File::create(&tmp)?;
    file.lock()?;
    file.write_all(&serde_json::to_vec(holder)?)?;
    step::at(Step::TicketWritten);
    std::fs::rename(&tmp, path)?;
    Ok(file)
}

/// `None` if there is nothing at `path`. Any other failure to look is an error: taken for
/// "nothing", it would hide a holder or a waiter.
fn there<T>(looked: std::io::Result<T>, path: &Path) -> Result<Option<T>> {
    match looked {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// What is in `dir`; nothing if there is no such directory.
fn list(dir: &Path) -> Result<Vec<PathBuf>> {
    let paths = std::fs::read_dir(dir).and_then(|all| all.map(|e| Ok(e?.path())).collect());
    Ok(there(paths, dir)?.unwrap_or_default())
}

/// The slot record or ticket at `path`; `None` if there is none.
fn read_holder(path: &Path) -> Result<Option<Holder>> {
    let Some(bytes) = there(std::fs::read(path), path)? else {
        return Ok(None);
    };
    let holder = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "{} is damaged; delete it once no command that kr started is running",
            path.display()
        )
    })?;
    Ok(Some(holder))
}

/// [`read_holder`] for a slot or ticket that nobody else has the lock of: the caller has it.
/// A damaged one counts as none. kr replaces it as a whole, so only a power failure leaves
/// one, when the rename reached the disk and the content did not; and no command that kr
/// started has outlived that.
fn read_left(path: &Path) -> Result<Option<Holder>> {
    match read_holder(path) {
        Err(e) if e.is::<serde_json::Error>() => Ok(None),
        read => read,
    }
}

/// True if the record of a slot that nobody else has the lock of names a command group that
/// still has live processes.
fn orphan_alive(path: &Path) -> Result<bool> {
    Ok(read_left(path)?.is_some_and(|h| {
        matches!(
            recorded_command(&h),
            Recorded::Same(_) | Recorded::Unproven(_)
        )
    }))
}

/// What has become of the command group a slot record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    /// No command, or its group has no processes left.
    Gone,
    /// Its leader still runs: same process ID, same start time.
    Same(u32),
    /// The group's ID now belongs to a process that started at another time. A group
    /// ID is not reused while the group lives, so kr's group is gone.
    Reused,
    /// The group has processes, but kr cannot prove it is the recorded one: the record
    /// has no start time (older kr), or the leader has exited.
    Unproven(u32),
}

fn recorded_command(h: &Holder) -> Recorded {
    let Some(pgid) = h.child_pid else {
        return Recorded::Gone;
    };
    let leader = hold::start_time(pgid);
    match (h.child_started, leader) {
        (Some(recorded), Some(now)) if recorded == now => Recorded::Same(pgid),
        (Some(_), Some(_)) => Recorded::Reused,
        _ if group_alive(pgid) => Recorded::Unproven(pgid),
        _ => Recorded::Gone,
    }
}

fn group_alive(pgid: u32) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    // SAFETY: signal 0 only checks whether the group exists; nothing is sent.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// True if `pid` is this process or one of its ancestors.
pub fn is_ancestor(pid: u32) -> bool {
    let mut current = std::process::id();
    for _ in 0..64 {
        if current == pid {
            return true;
        }
        match parent_of(current) {
            Some(parent) if parent != current && parent != 0 => current = parent,
            _ => return false,
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is a properly sized, writable proc_bsdinfo.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some(info.pbi_ppid)
}

#[cfg(not(target_os = "macos"))]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// A held slot. Dropping it gives the slot back.
#[derive(Debug)]
pub struct Slot {
    resource: Resource,
    index: u32,
    _lock: File,
    record: PathBuf,
    holder: Holder,
}

impl Slot {
    pub fn resource(&self) -> Resource {
        self.resource
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    /// Records the PID of the command running under this slot, for `kr queue`.
    pub fn set_child_pid(&mut self, pid: u32) -> Result<()> {
        self.holder.child_pid = Some(pid);
        self.holder.child_started = hold::start_time(pid);
        self.write_holder()
    }

    /// Records when kr takes this slot back (ADR 0030), for waiters should kr go away.
    pub fn set_limits(&mut self, limits: hold::Limits) -> Result<()> {
        self.holder.limits = Some(limits);
        self.write_holder()
    }

    /// The holder record as last written.
    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    /// Records the last CPU progress of the command, for `kr queue` and for waiters
    /// should kr go away.
    pub fn set_progress(&mut self, progress: hold::Progress) -> Result<()> {
        self.holder.progress = Some(progress);
        self.write_holder()
    }

    fn write_holder(&self) -> Result<()> {
        write_record(&self.record, &self.holder)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Before the lock goes: after that, the record is the next holder's.
        let _ = std::fs::remove_file(&self.record);
        step::at(Step::RecordRemoved);
    }
}

/// A place in the queue. Dropping it leaves the queue.
#[derive(Debug)]
pub struct Ticket {
    pool: Pool,
    resource: Resource,
    path: PathBuf,
    holder: Holder,
    file: File,
    resumed: bool,
    reserve: bool,
}

impl Ticket {
    /// True if this ticket took over the waiter's earlier reservation.
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    /// Leaves the queue but keeps the place for [`RESERVATION`], for the same task
    /// from the same worktree. Without a worktree, it just leaves.
    pub fn leave_reservation(mut self) {
        self.reserve = true;
    }

    /// Leaves the turn to the others while nothing this waiter wants is free. Its place
    /// and its claim to what it wants stay.
    pub fn step_aside(&mut self) -> Result<()> {
        self.move_to(self.pool.aside_dir(self.resource), "json")
    }

    /// Like [`Ticket::step_aside`], and gives up the claim too: the waiter is held up by
    /// something else and could not use what it wants now. Call it again and again while
    /// that lasts, so that the waiter counts as alive.
    pub fn stop_claiming(&mut self) -> Result<()> {
        self.move_to(self.pool.aside_dir(self.resource), "idle")?;
        self.touch()
    }

    /// Takes the place in the queue again.
    pub fn rejoin(&mut self) -> Result<()> {
        self.move_to(self.pool.queue_dir(self.resource), "json")
    }

    fn move_to(&mut self, dir: PathBuf, extension: &str) -> Result<()> {
        let name = self.path.file_name().context("a ticket has a name")?;
        let to = dir.join(name).with_extension(extension);
        if to == self.path {
            return Ok(());
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::rename(&self.path, &to)
            .with_context(|| format!("failed to move {}", self.path.display()))?;
        self.path = to;
        Ok(())
    }

    /// Which of the things this waiter wants it may take now, if any: a free one that no
    /// earlier waiter claims.
    pub fn pick(&self, is_free: impl Fn(&str) -> bool) -> Result<Option<String>> {
        self.touch()?;
        Ok(self.claims(is_free)?.0)
    }

    /// Whether it is this waiter's turn for a slot together with something it wants.
    pub fn turn(&self, capacity: u32, is_free: impl Fn(&str) -> bool) -> Result<Turn> {
        self.touch()?;
        let (position, free) = self.position_and_free(capacity)?;
        if position >= free {
            return Ok(Turn::NotYet);
        }
        let (mine, returning) = self.claims(is_free)?;
        Ok(match mine {
            // Earlier waiters aside that can go on now are about to rejoin the queue.
            _ if position + returning >= free => Turn::NotYet,
            Some(thing) => Turn::Take(thing),
            None => Turn::NothingFree,
        })
    }

    /// What this waiter may take, and how many earlier waiters in `aside` may take
    /// something too.
    fn claims(&self, is_free: impl Fn(&str) -> bool) -> Result<(Option<String>, usize)> {
        let mut claimants = self.pool.claimants(self.resource)?;
        let Some(me) = claimants.iter().position(|w| w.path == self.path) else {
            return Ok((None, 0));
        };
        let wants: Vec<&[String]> = claimants
            .iter()
            .filter_map(|w| w.holder.wants.as_ref())
            .map(|w| w.any_of.as_slice())
            .collect();
        let wanted: BTreeSet<&str> = wants
            .iter()
            .take(me + 1)
            .flat_map(|w| w.iter())
            .map(String::as_str)
            .collect();
        let free = wanted.into_iter().filter(|t| is_free(t)).collect();
        let mut given = assign(&wants, &free);
        given.truncate(me + 1);
        claimants.truncate(me);
        let aside = self.pool.aside_dir(self.resource);
        let returning = claimants
            .iter()
            .zip(&given)
            .filter(|(w, given)| given.is_some() && w.path.starts_with(&aside))
            .count();
        Ok((given.pop().flatten(), returning))
    }

    /// Marks this waiter alive now, should it go away without leaving the queue.
    fn touch(&self) -> Result<()> {
        Ok(self.file.set_modified(SystemTime::now())?)
    }

    /// How many live waiters are ahead of this ticket.
    pub fn position(&self, capacity: u32) -> Result<usize> {
        let status = self.pool.status(self.resource, capacity)?;
        status
            .waiters
            .iter()
            .position(|w| w.path == self.path)
            .context("queue ticket disappeared")
    }

    /// How many live waiters are ahead of this ticket, and how many slots are free.
    fn position_and_free(&self, capacity: u32) -> Result<(usize, usize)> {
        let status = self.pool.status(self.resource, capacity)?;
        let Some(position) = status.waiters.iter().position(|w| w.path == self.path) else {
            bail!("queue ticket {} disappeared", self.path.display());
        };
        let free = (capacity as usize).saturating_sub(status.holders.len());
        Ok((position, free))
    }

    /// Takes a slot if one is free and no earlier waiter is still entitled to it.
    pub fn try_acquire(&self, capacity: u32) -> Result<Option<Slot>> {
        self.touch()?;
        let (position, free) = self.position_and_free(capacity)?;
        if position >= free {
            return Ok(None);
        }
        self.pool.try_acquire(self.resource, capacity, &self.holder)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.reserve {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub resource: Resource,
    pub capacity: u32,
    pub holders: Vec<HeldSlot>,
    pub waiters: Vec<Waiter>,
}

/// A slot taken back from its holder because it went over a limit (ADR 0030).
#[derive(Debug, Clone)]
pub struct Reclaimed {
    pub resource: Resource,
    pub slot: u32,
    pub holder: Holder,
    pub over: hold::Over,
    /// How many processes of the tree were ended.
    pub processes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct HeldSlot {
    pub slot: u32,
    /// `None` if the slot changed hands just now.
    pub holder: Option<Holder>,
    /// kr is gone but the command it started still runs.
    pub orphan: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Waiter {
    #[serde(skip)]
    path: PathBuf,
    #[serde(flatten)]
    pub holder: Holder,
}

impl Waiter {
    pub fn ticket_path(&self) -> &Path {
        &self.path
    }
}

/// Expected wait for each waiter, in queue order.
///
/// Each held slot frees up after `avg_hold` minus how long it has been held (never
/// below zero); each waiter takes the slot that frees up first and then holds it for
/// `avg_hold`.
pub fn estimate_waits(
    avg_hold: Duration,
    capacity: u32,
    held_for: &[Duration],
    waiters: usize,
) -> Vec<Duration> {
    let mut free_at: Vec<Duration> = held_for
        .iter()
        .map(|h| avg_hold.saturating_sub(*h))
        .collect();
    free_at.resize(free_at.len().max(capacity as usize), Duration::ZERO);
    (0..waiters)
        .map(|_| {
            let (i, &t) = free_at
                .iter()
                .enumerate()
                .min_by_key(|(_, t)| **t)
                .expect("capacity is at least one");
            free_at[i] = t + avg_hold;
            t
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_things_go_to_the_earliest_waiter_that_can_use_them() {
        let list = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let given = |wants: &[&str], free: &str| {
            let wants: Vec<Vec<String>> = wants.iter().map(|w| list(w)).collect();
            let wants: Vec<&[String]> = wants.iter().map(Vec::as_slice).collect();
            let free = free.split_whitespace().collect();
            assign(&wants, &free)
                .into_iter()
                .map(|given| given.unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(given(&["a b", "a b", "a b"], "a b"), "a b -");
        // The first in line keeps its claim to the one thing it asked for.
        assert_eq!(given(&["a", "a b", "a"], "a b"), "a b -");
        // A waiter with a choice does not take the only choice of a later one.
        assert_eq!(given(&["a b", "a"], "a b"), "b a");
        // But it does not go without for it.
        assert_eq!(given(&["a b", "a"], "a"), "a -");
        // Nobody holds back what the earlier waiter cannot use.
        assert_eq!(given(&["x", "a b"], "a"), "- a");
    }

    #[test]
    fn a_slot_and_a_device_are_wanted_only_as_far_as_they_let_one_more_go_on() {
        let none: [&str; 0] = [];
        let waiter = |any_of: &[&str]| Holder {
            project: None,
            task: "waits".into(),
            pid: 1,
            child_pid: None,
            child_started: None,
            started: Timestamp::now(),
            worktree: None,
            limits: None,
            progress: None,
            wants: (!any_of.is_empty()).then(|| Wants {
                any_of: any_of.iter().map(|t| (*t).to_owned()).collect(),
                kind: "default".into(),
                only: None,
            }),
        };
        let wanted = |waiters: &[&[&str]], slots: usize, free: &[&str]| {
            let waiters: Vec<Holder> = waiters.iter().map(|w| waiter(w)).collect();
            let waiters: Vec<&Holder> = waiters.iter().collect();
            would_help(&waiters, slots, &free.iter().copied().collect(), "a")
        };
        assert!(!wanted(&[], 0, &[]), "nobody waits");
        // Just a slot.
        assert!(wanted(&[&[]], 0, &[]));
        assert!(!wanted(&[&[]], 1, &[]), "there is one for it");
        assert!(wanted(&[&[], &[]], 1, &[]), "not for the second");
        // A device: this one, or one of several.
        assert!(wanted(&[&["a"]], 3, &[]));
        assert!(wanted(&[&["a", "b"]], 3, &[]));
        assert!(!wanted(&[&["a", "b"]], 3, &["b"]));
        assert!(wanted(&[&["a", "b"], &["a", "b"]], 3, &["b"]));
        // It has its device and lacks a slot.
        assert!(wanted(&[&["b"]], 0, &["b"]));
        // Neither would do for it.
        assert!(!wanted(&[&["c"]], 0, &[]));
        assert!(wanted(&[&["c"], &none], 0, &[]), "but for the next one");
    }
}
