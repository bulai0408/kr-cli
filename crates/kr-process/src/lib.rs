//! The commands kr starts, how they are ended, and the locks that wait for that (ADR 0036).
//!
//! kr signals only what it started itself. A process or group ID names whoever has it at the
//! moment, and IDs are given out again, so there are two ways to signal here and no other in
//! kr (`clippy.toml` forbids `libc::kill`):
//!
//! - the group of an [`OwnChild`], which kr started and has not reaped. Until then nobody else
//!   gets its ID, nor that of the group it leads.
//! - a descendant that left the group. It is known by the kernel's unique ID, which is never
//!   given out twice. Each signal reads its identity anew and names it to the kernel, which
//!   compares and sends in one step.
//!
//! Nothing here hands out a target for a signal. Process IDs that others see are to be shown.
//!
//! A [`Lock`] (a slot, a device) knows which commands were started for it, and is not given
//! back before all of them are collected.

#[cfg(test)]
mod fake;
mod lock;
mod own;
mod sys;
mod tree;

pub use lock::{Lock, Uncollected};
pub use own::{Ended, INNER_VAR, KILL_CONFIRM, Look, OwnChild, grace};
pub use tree::{Sample, sample};

/// Who a process is, from one look of the kernel's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// Never given to another process until the system restarts.
    pub unique: u64,
    /// That of the process that forked it. 1, launchd, if it became another program (exec)
    /// after that one was gone.
    pub parent: u64,
    /// Changes when the ID gets a new owner, and when the process becomes another program.
    pub version: i32,
}

/// What came of a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Yes,
    /// Nobody has this ID and version any more.
    NotThere,
    /// It is another user's process, or this system cannot send a signal to an identity (macOS
    /// before 14.4).
    Refused,
}

/// What kr asks the system about processes. There is no way to signal a mere ID.
pub trait System {
    /// `None` if no process has the ID, or it runs nothing any more: it is exiting, or waits for
    /// its parent to reap it.
    fn identity(&self, pid: u32) -> Option<Identity>;
    fn group(&self, pgid: u32) -> Vec<u32>;
    fn children(&self, pid: u32) -> Vec<u32>;
    /// CPU time in nanoseconds.
    fn cpu(&self, pid: u32) -> Option<u64>;
    /// Signals process `pid` if it is still the one with `version`. The system must compare and
    /// send in one step.
    fn signal(&self, pid: u32, version: i32, signal: i32) -> Sent;
}

/// This machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct Machine;

impl System for Machine {
    fn identity(&self, pid: u32) -> Option<Identity> {
        sys::identity(pid)
    }
    fn group(&self, pgid: u32) -> Vec<u32> {
        sys::group(pgid)
    }
    fn children(&self, pid: u32) -> Vec<u32> {
        sys::children(pid)
    }
    fn cpu(&self, pid: u32) -> Option<u64> {
        sys::cpu(pid)
    }
    fn signal(&self, pid: u32, version: i32, signal: i32) -> Sent {
        sys::signal(pid, version, signal)
    }
}

/// This machine, with one more process in every group. No signal ends it, and none is sent. For
/// tests.
pub struct OneStays;

impl OneStays {
    /// More than the system gives out.
    pub const PID: u32 = 4_000_000;
}

impl System for OneStays {
    fn identity(&self, pid: u32) -> Option<Identity> {
        let it = Identity {
            unique: u64::MAX,
            parent: 1,
            version: 1,
        };
        match pid {
            Self::PID => Some(it),
            _ => Machine.identity(pid),
        }
    }
    fn group(&self, pgid: u32) -> Vec<u32> {
        let mut group = Machine.group(pgid);
        group.push(Self::PID);
        group
    }
    fn children(&self, pid: u32) -> Vec<u32> {
        match pid {
            Self::PID => Vec::new(),
            _ => Machine.children(pid),
        }
    }
    fn cpu(&self, pid: u32) -> Option<u64> {
        Machine.cpu(pid)
    }
    fn signal(&self, pid: u32, version: i32, signal: i32) -> Sent {
        match pid {
            Self::PID => Sent::Yes,
            _ => Machine.signal(pid, version, signal),
        }
    }
}

/// When process `pid`, of any user, started, as the system reports it: microseconds since the
/// epoch on macOS, clock ticks since boot on Linux. Only compared for equality. `None` if there
/// is no such process.
pub fn start_time(pid: u32) -> Option<u64> {
    sys::started(pid)
}
