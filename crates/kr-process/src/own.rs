use std::io;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::lock::{Carried, Lock, Uncollected};
use crate::tree::{Family, Sample};
use crate::{System, stop};

/// How long processes may take to go after SIGKILL before kr gives up on them.
pub const KILL_CONFIRM: Duration = Duration::from_secs(5);

/// Set for every command started here, so that a kr in it knows that another one waits for it.
/// Whether that one has a slot does not matter, so `KR_HELD` does not tell.
pub const INNER_VAR: &str = "KR_INNER";

/// How long a command that is asked to stop has until SIGKILL. Shorter if this kr itself runs
/// in another one, so that it can clean up before the outer one's time is over (ADR 0036).
pub fn grace() -> Duration {
    let is_inner = std::env::var_os(INNER_VAR).is_some();
    Duration::from_secs(if is_inner { 5 } else { 15 })
}

/// The files a command carries for its locks get the first free numbers from here on, out of the
/// way of those that scripts use themselves (`exec 3<…`).
const FIRST_FILE: i32 = 100;

/// Keeps `file` open in the command that is being started, under another number. That one is not
/// close-on-exec, so what the command starts has it too.
fn hand_on(file: RawFd) -> io::Result<()> {
    // SAFETY: plain fcntl(2).
    match unsafe { libc::fcntl(file, libc::F_DUPFD, FIRST_FILE) } {
        // EINVAL if the limit is below that number.
        -1 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
        _ => Ok(()),
    }
}

/// How often [`OwnChild::end`] looks.
const POLL: Duration = Duration::from_millis(20);

/// A command kr started, as the leader of a group of its own. It is over once it is collected
/// (ADR 0036):
///
/// - It exited by itself, with an exit code, and kr had no reason to stop it ([`Look::Exited`]).
///   What it left in the background is meant to go on.
/// - It was stopped: by [`Self::stop`], by a stop signal to kr ([`stop::catch`]), by a signal
///   that killed the leader, or because this value was dropped. Then its group and the
///   descendants kr has seen get a signal, SIGKILL after `grace`, and all of them must be gone.
///
/// A stop signal to kr is passed on as it came. A second one, a second or more after the first,
/// means SIGKILL at once, whatever the command is being stopped for. Neither concerns one that
/// kr needs to clean up ([`Self::outlasting_stop_signals`]).
///
/// While the leader is not reaped, nobody else gets its ID or its group's (XNU keeps both:
/// `forkproc` in `bsd/kern/kern_fork.c`), so a signal to the group reaches only what the
/// command started. It is reaped last, and no signal is sent after that.
///
/// Nothing here waits, except for [`Self::end`] and `Drop`.
pub struct OwnChild {
    child: Child,
    system: &'static (dyn System + Sync),
    grace: Duration,
    follows_stop: bool,
    /// The stop signal to kr that it got.
    stopped_by: Option<i32>,
    family: Family,
    phase: Phase,
    /// Until it is over.
    carried: Option<Carried>,
}

enum Phase {
    Runs,
    /// Since when it was asked to stop.
    Stopping(Instant),
    /// Since when it gets SIGKILL.
    Killed(Instant),
    Over(Ended),
}

/// What [`OwnChild::look`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Look {
    Runs,
    /// The leader exited by itself, and nothing asked the command to stop yet, no stop signal
    /// either. The caller has to say what that means, or it stays so. Is the command over a
    /// limit? Then [`OwnChild::stop`] ends what it left too. If not: [`OwnChild::leave`].
    Exited,
    /// It was asked to stop, and something of it is still there.
    Stopping,
    Over(Ended),
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    /// Of the leader. `None` if even that did not go.
    pub status: Option<ExitStatus>,
    /// The processes that are still there [`KILL_CONFIRM`] after SIGKILL. If there are any, the
    /// command is not collected and its locks are not given back.
    pub left: Vec<u32>,
    /// The stop signal to kr that it was passed.
    pub stopped_by: Option<i32>,
}

impl Ended {
    /// Fails if it is not collected.
    pub fn collected(&self) -> Result<(), Uncollected> {
        match self.left.is_empty() {
            true => Ok(()),
            false => Err(Uncollected {
                left: self.left.clone(),
            }),
        }
    }
}

/// What became of the leader, which is not reaped yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leader {
    Runs,
    Exited,
    KilledBySignal,
}

impl OwnChild {
    /// Starts the command, which follows the stop signals to kr. `locks` are not given back
    /// before it is collected, and it carries them: if kr is killed, they stay held until the
    /// command is gone. Once it is asked to stop, it has `grace` until SIGKILL. `system` is
    /// [`crate::Machine`], but for tests. A `command` is for one start.
    ///
    /// From here on kr catches these signals: in a group of its own, the command gets none from
    /// the terminal, and would go on alone if one ended kr.
    pub fn spawn(
        system: &'static (dyn System + Sync),
        command: &mut Command,
        locks: &[Lock],
        grace: Duration,
    ) -> io::Result<Self> {
        stop::catch()?;
        let carried = Carried::start(locks).map_err(io::Error::other)?;
        let files = carried.files();
        let carries = !files.is_empty();
        command.env(INNER_VAR, "1").process_group(0);
        if carries {
            // SAFETY: between fork and exec only fcntl(2) is called, on files that stay open at
            // least until `spawn` returns. Nothing is allocated and no lock is taken.
            unsafe { command.pre_exec(move || files.iter().try_for_each(|file| hand_on(*file))) };
        }
        #[expect(clippy::disallowed_methods, reason = "this is the place for it")]
        let child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                carried.collected();
                return Err(match e.raw_os_error() {
                    Some(libc::EMFILE) if carries => io::Error::other(format!(
                        "{e}: a command gets its slot as an open file numbered {FIRST_FILE} or higher; raise the limit (`ulimit -n`)"
                    )),
                    _ => e,
                });
            }
        };
        Ok(Self {
            family: Family::of(system, child.id()),
            child,
            system,
            grace,
            follows_stop: true,
            stopped_by: None,
            phase: Phase::Runs,
            carried: Some(carried),
        })
    }

    /// A stop signal to kr does not stop it: kr needs it to clean up, or ends it in its turn.
    pub fn outlasting_stop_signals(mut self) -> Self {
        self.follows_stop = false;
        self
    }

    /// To show, or to compare.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Reads its processes. `None` if there are none. What is seen here is ended with the
    /// command even if it leaves the group and its parent exits (ADR 0032).
    pub fn sample(&mut self) -> Option<Sample> {
        self.family.look(self.system)
    }

    /// Asks the command to stop, also what its leader left if that exited already. False if
    /// nothing was left to stop, or if it is stopping already; then it gets the signal too, but
    /// no more time.
    pub fn stop(&mut self, signal: i32) -> io::Result<bool> {
        match self.look()? {
            Look::Over(_) => return Ok(false),
            Look::Exited if self.left().is_empty() => {
                self.collect()?;
                return Ok(false);
            }
            _ => {}
        }
        Ok(self.pass_on(signal))
    }

    /// True if that is what asks it to stop.
    fn pass_on(&mut self, signal: i32) -> bool {
        let is_first = matches!(self.phase, Phase::Runs);
        match is_first {
            true => self.begin_stop(signal),
            false => self.signal(signal),
        }
        is_first
    }

    /// Accepts that the command exited by itself: what it left goes on. Does nothing unless it
    /// did ([`Look::Exited`]).
    pub fn leave(&mut self) -> io::Result<()> {
        if self.look()? == Look::Exited {
            self.collect()?;
        }
        Ok(())
    }

    fn begin_stop(&mut self, signal: i32) {
        self.signal(signal);
        self.phase = Phase::Stopping(Instant::now());
    }

    /// Whether the command is over, and how it ended. Does what is due: to be called again and
    /// again until then.
    pub fn look(&mut self) -> io::Result<Look> {
        if let Phase::Over(ended) = &self.phase {
            return Ok(Look::Over(ended.clone()));
        }
        let leader = match self.leader() {
            Ok(leader) => leader,
            Err(e) => {
                // Somebody else reaped it, so its ID may be anybody's: no more signals.
                self.give_up(vec![self.id()]);
                return Err(e);
            }
        };
        if let Some(signal) = stop::signal()
            && self.follows_stop
            && self.stopped_by.is_none()
        {
            self.stopped_by = Some(signal);
            self.pass_on(signal);
        }
        if matches!(self.phase, Phase::Runs) {
            match leader {
                Leader::Runs => return Ok(Look::Runs),
                Leader::Exited => return Ok(Look::Exited),
                Leader::KilledBySignal => self.begin_stop(libc::SIGTERM),
            }
        }
        let left = self.left();
        if left.is_empty() && leader != Leader::Runs {
            return self.collect().map(Look::Over);
        }
        match self.phase {
            Phase::Stopping(since) if since.elapsed() >= self.grace || self.is_urgent() => {
                self.signal(libc::SIGKILL);
                self.phase = Phase::Killed(Instant::now());
            }
            Phase::Killed(since) if since.elapsed() >= KILL_CONFIRM => {
                return Ok(Look::Over(self.give_up(left)));
            }
            // Also to what was started a moment ago.
            Phase::Killed(_) => self.signal(libc::SIGKILL),
            _ => {}
        }
        Ok(Look::Stopping)
    }

    /// Whoever stops kr does not want to wait for the command. What kr needs to clean up still has
    /// its time.
    fn is_urgent(&self) -> bool {
        self.follows_stop && stop::again()
    }

    /// Stops the command, also what its leader left if that exited already, and waits until it
    /// is over. Too late for that once it was left or found over.
    pub fn end(&mut self) -> io::Result<Ended> {
        self.stop(libc::SIGTERM)?;
        loop {
            if let Look::Over(ended) = self.look()? {
                return Ok(ended);
            }
            std::thread::sleep(POLL);
        }
    }

    /// True once the leader itself has ended. Neither reaps nor ends anything.
    pub fn has_exited(&self) -> io::Result<bool> {
        match self.phase {
            Phase::Over(_) => Ok(true),
            _ => Ok(self.leader()? != Leader::Runs),
        }
    }

    fn leader(&self) -> io::Result<Leader> {
        // SAFETY: plain data; all zeros is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        loop {
            // SAFETY: the buffer is a writable siginfo_t. WNOWAIT leaves the child as it is.
            let done = unsafe { libc::waitid(libc::P_PID, self.id(), &mut info, options) };
            if done == 0 {
                // SAFETY: waitid filled it, with 0 if the child still runs.
                let ended = unsafe { info.si_pid() } != 0;
                return Ok(match (ended, info.si_code) {
                    (false, _) => Leader::Runs,
                    (true, libc::CLD_EXITED) => Leader::Exited,
                    (true, libc::CLD_KILLED | libc::CLD_DUMPED) => Leader::KilledBySignal,
                    // macOS also tells of one that is only suspended, though nobody asked.
                    (true, _) => Leader::Runs,
                });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Those that are still there of the group and of the descendants seen.
    fn left(&mut self) -> Vec<u32> {
        self.family.look(self.system);
        let left = self.family.left(self.system);
        // The group is asked as a whole too: by the time kr looks at those it listed, they may
        // all have exited and left others behind. Nor may kr look at processes everywhere.
        match left.is_empty() && self.group_is_there() {
            true => vec![self.id()],
            false => left,
        }
    }

    fn signal(&mut self, signal: i32) {
        self.family.look(self.system);
        let group = || self.kill_group(signal) == 0;
        self.family.signal(self.system, signal, &group);
    }

    /// Whether the group has a process that kr could signal. For a group of nothing but a
    /// zombie, macOS says EPERM.
    fn group_is_there(&self) -> bool {
        self.kill_group(0) == 0
    }

    fn kill_group(&self, signal: i32) -> i32 {
        let group = libc::pid_t::try_from(self.id()).expect("the system gave this ID");
        // kill(2) takes 0 and -1 for whole crowds.
        assert!(group > 1, "a child has an ID of its own");
        // SAFETY: plain kill(2).
        #[expect(
            clippy::disallowed_methods,
            reason = "the one group kr can be sure of: its leader is kr's child and not reaped"
        )]
        unsafe {
            libc::kill(-group, signal)
        }
    }

    /// Gives its ID back to the system, and the locks may go.
    fn collect(&mut self) -> io::Result<Ended> {
        let status = Some(self.child.wait()?);
        if let Some(carried) = self.carried.take() {
            carried.collected();
        }
        Ok(self.over(status, Vec::new()))
    }

    /// The locks stay, and so does the leader's ID if it is a zombie.
    fn give_up(&mut self, left: Vec<u32>) -> Ended {
        if let Some(carried) = self.carried.take() {
            carried.left(&left);
        }
        self.over(None, left)
    }

    fn over(&mut self, status: Option<ExitStatus>, left: Vec<u32>) -> Ended {
        let ended = Ended {
            status,
            left,
            stopped_by: self.stopped_by,
        };
        self.phase = Phase::Over(ended.clone());
        ended
    }
}

impl Drop for OwnChild {
    /// Whatever went wrong around it, the command does not go on without kr watching.
    fn drop(&mut self) {
        let _ = self.end();
    }
}
