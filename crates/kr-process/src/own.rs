use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};

use crate::{Machine, RunningCommand, System};

/// A child of this process that leads its own group and has not been reaped, whether it still
/// runs or not. While this value lives, nobody else gets its ID or its group's (XNU keeps both
/// until the process is reaped: `forkproc` in `bsd/kern/kern_fork.c`), so a signal to the group
/// reaches only what the child started. [`Self::reap`] consumes it: after that there is
/// nothing left to signal by.
#[derive(Debug)]
pub struct OwnChild {
    child: Child,
    command: RunningCommand,
}

impl OwnChild {
    /// Starts the command as the leader of a new group.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let command = RunningCommand::of(child.id());
        Ok(Self { child, command })
    }

    /// To show, or to compare.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// What a record needs, so that others find the command without this process.
    pub fn command(&self) -> &RunningCommand {
        &self.command
    }

    /// True once the child itself has ended. It is not reaped yet.
    pub fn has_exited(&self) -> io::Result<bool> {
        // SAFETY: plain data; all zeros is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        loop {
            // SAFETY: the buffer is a writable siginfo_t. WNOWAIT leaves the child as it is.
            let done = unsafe { libc::waitid(libc::P_PID, self.id(), &mut info, options) };
            if done == 0 {
                // SAFETY: waitid filled it, with 0 if the child still runs.
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// True if a process of the group still runs, the child or another.
    pub fn group_runs(&self) -> bool {
        let group = Machine.group(self.id());
        group.into_iter().any(|p| Machine.identity(p).is_some())
    }

    /// Signals every process of the group.
    pub fn signal_group(&self, signal: i32) {
        let Ok(group) = libc::pid_t::try_from(self.id()) else {
            return;
        };
        // kill(2) takes 0 and -1 for whole crowds.
        assert!(group > 1, "a child has an ID of its own");
        // SAFETY: plain kill(2). The group is this child's, as it is not reaped.
        #[expect(clippy::disallowed_methods, reason = "the one group kr can be sure of")]
        unsafe {
            libc::kill(-group, signal)
        };
    }

    /// Waits for the child to end and gives its ID back to the system.
    pub fn reap(mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}
