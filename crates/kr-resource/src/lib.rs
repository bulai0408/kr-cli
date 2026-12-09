//! Resource layer (ADR 0004): named resources with a capacity, one lock file per slot,
//! and a first-come-first-served queue shared by every project on the machine.
//!
//! Layout under the pool root (`<state dir>/resources`):
//!
//! ```text
//! <resource>/slot-<N>.lock       held with File::try_lock; content = holder JSON
//! <resource>/queue/<ns>-<pid>-<seq>.json  one ticket per waiter, locked by its owner
//! ```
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
//! The command kr runs under a slot gets its own process group, recorded in the slot
//! file. If kr is killed, the lock goes away but the record stays; the slot counts as
//! held ("orphan") while any process of that group is alive, so killing kr never lets
//! two heavy jobs run at once. The slot file also records the limits of the hold and
//! the command's last CPU progress, so a stuck or overlong hold is taken back, by its kr
//! or, when that kr is gone, by a waiter ([`hold`], ADR 0030).

pub mod hold;
pub mod legacy;

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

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

    fn queue_dir(&self, res: Resource) -> PathBuf {
        self.dir(res).join("queue")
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
            match file.try_lock() {
                Ok(()) if orphan_alive(&path) => continue,
                Ok(()) => {
                    let mut slot = Slot {
                        resource: res,
                        index,
                        file,
                        holder: Holder {
                            started: Timestamp::now(),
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
        // Lock before the ticket becomes visible, so nobody mistakes it for a dead waiter.
        let tmp = queue.join(format!(".{name}.tmp"));
        let mut file = File::create(&tmp)?;
        file.lock()?;
        file.write_all(&serde_json::to_vec(holder)?)?;
        let path = queue.join(name);
        std::fs::rename(&tmp, &path)?;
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
    /// rewritten as this waiter's ticket. It keeps its name, so its place.
    fn resume(&self, res: Resource, holder: &Holder) -> Result<Option<Ticket>> {
        if holder.worktree.is_none() {
            return Ok(None);
        }
        for path in self.ticket_paths(res) {
            let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            // A live waiter, or someone checking this ticket right now.
            if file.try_lock().is_err() {
                continue;
            }
            // Removed as expired between opening and locking.
            let Ok(on_disk) = std::fs::metadata(&path) else {
                continue;
            };
            let opened = file.metadata()?;
            if (on_disk.dev(), on_disk.ino()) != (opened.dev(), opened.ino()) {
                continue;
            }
            let Some(reserved) = reservation(&path) else {
                continue;
            };
            if (&reserved.task, &reserved.worktree) != (&holder.task, &holder.worktree) {
                continue;
            }
            let holder = Holder {
                started: reserved.started,
                ..holder.clone()
            };
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(&serde_json::to_vec(&holder)?)?;
            file.set_modified(SystemTime::now())?;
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

    /// Ticket files of `res`, in queue order.
    fn ticket_paths(&self, res: Resource) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.queue_dir(res)) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        paths
    }

    /// True if someone holds slot `index` of `res`, or an orphaned command still runs in it.
    pub fn is_held(&self, res: Resource, index: u32) -> bool {
        self.slot_state(res, index) != SlotState::Free
    }

    fn slot_state(&self, res: Resource, index: u32) -> SlotState {
        let path = self.slot_path(res, index);
        let Ok(file) = File::open(&path) else {
            return SlotState::Free;
        };
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => SlotState::Held,
            _ if orphan_alive(&path) => SlotState::Orphan,
            _ => SlotState::Free,
        }
    }

    /// The holder record of slot `index`, if it can be read.
    pub fn holder(&self, res: Resource, index: u32) -> Option<Holder> {
        read_holder(&self.slot_path(res, index))
    }

    /// Indexes of the slot files of `res`, in order.
    fn slot_indexes(&self, res: Resource) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir(self.dir(res)) else {
            return Vec::new();
        };
        let mut indexes: Vec<u32> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix("slot-")?
                    .strip_suffix(".lock")?
                    .parse()
                    .ok()
            })
            .collect();
        indexes.sort_unstable();
        indexes
    }

    /// Current holders and waiters. Removes tickets of dead waiters.
    pub fn status(&self, res: Resource, capacity: u32) -> Result<Status> {
        let mut holders = Vec::new();
        for index in self.slot_indexes(res) {
            let state = self.slot_state(res, index);
            if state != SlotState::Free {
                holders.push(HeldSlot {
                    slot: index,
                    holder: self.holder(res, index),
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
        for index in self.slot_indexes(res) {
            let path = self.slot_path(res, index);
            let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            // A live kr watches its own command.
            if file.try_lock().is_err() {
                continue;
            }
            let Some(mut holder) = read_holder(&path) else {
                continue;
            };
            let pgid = match recorded_command(&holder) {
                Recorded::Same(pgid) => pgid,
                Recorded::Reused => {
                    // Left by a kr that was killed; clear it, so the slot is free.
                    file.set_len(0)?;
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
                file.set_len(0)?;
                file.rewind()?;
                file.write_all(&serde_json::to_vec(&holder)?)?;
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
        let mut waiters = Vec::new();
        for path in self.ticket_paths(res) {
            let Ok(file) = File::open(&path) else {
                continue; // just left the queue
            };
            match file.try_lock() {
                Ok(()) => {
                    if reservation(&path).is_none() {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                Err(TryLockError::WouldBlock) => {
                    if let Some(holder) = std::fs::read(&path)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                    {
                        waiters.push(Waiter { path, holder });
                    }
                }
                Err(TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("failed to check {}", path.display()));
                }
            }
        }
        Ok(waiters)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Held,
    Orphan,
}

/// The waiter a ticket nobody holds is reserved for, if its reservation still runs.
fn reservation(path: &Path) -> Option<Holder> {
    let alive = std::fs::metadata(path).ok()?.modified().ok()?;
    let gone_for = SystemTime::now().duration_since(alive).unwrap_or_default();
    if gone_for >= RESERVATION {
        return None;
    }
    read_holder(path).filter(|h| h.worktree.is_some())
}

fn read_holder(path: &Path) -> Option<Holder> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// True if the slot record names a command group that still has live processes.
fn orphan_alive(path: &Path) -> bool {
    read_holder(path).is_some_and(|h| {
        matches!(
            recorded_command(&h),
            Recorded::Same(_) | Recorded::Unproven(_)
        )
    })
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
    file: File,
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

    /// The holder record as written to the slot file.
    pub fn holder(&self) -> &Holder {
        &self.holder
    }

    /// Records the last CPU progress of the command, for `kr queue` and for waiters
    /// should kr go away.
    pub fn set_progress(&mut self, progress: hold::Progress) -> Result<()> {
        self.holder.progress = Some(progress);
        self.write_holder()
    }

    fn write_holder(&mut self) -> Result<()> {
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(&serde_json::to_vec(&self.holder)?)?;
        Ok(())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
        // Closing the file releases the lock.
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

    /// How many live waiters are ahead of this ticket.
    pub fn position(&self, capacity: u32) -> Result<usize> {
        let status = self.pool.status(self.resource, capacity)?;
        status
            .waiters
            .iter()
            .position(|w| w.path == self.path)
            .context("queue ticket disappeared")
    }

    /// Takes a slot if one is free and no earlier waiter is still entitled to it.
    pub fn try_acquire(&self, capacity: u32) -> Result<Option<Slot>> {
        // Marks this waiter alive now, should it go away without leaving the queue.
        self.file.set_modified(SystemTime::now())?;
        let status = self.pool.status(self.resource, capacity)?;
        let Some(position) = status.waiters.iter().position(|w| w.path == self.path) else {
            bail!("queue ticket {} disappeared", self.path.display());
        };
        let free = (capacity as usize).saturating_sub(status.holders.len());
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
    /// `None` if the holder info could not be read yet.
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
