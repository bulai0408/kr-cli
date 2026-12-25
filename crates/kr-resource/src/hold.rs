//! Watching the command that holds a slot (ADR 0030).
//!
//! A holder's command is its process group plus every descendant of the group's
//! members, including those launchd adopted after their parent exited (#104). Each
//! sample lists those processes and adds up their CPU time. The tree has
//! made progress when the list changed since the last progress, or the total grew by
//! at least [`Limits::min_cpu`] (1 s per 10 minutes of `stall_after`, ADR 0031): a
//! process that started or ended counts as progress, so a test runner that keeps
//! launching short-lived workers is never taken for stuck, while a wedged one whose
//! CPU time only creeps is. When the tree has made no progress for `stall_after`, or
//! the slot has been held for `max_hold`, kr ends the tree and the slot goes back.
//!
//! The decision is a pure function of samples ([`observe`], [`check`]), so tests replay
//! recorded samples; [`SystemProbe`] reads the real processes.

use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// When kr takes a slot back from its holder. `None` turns a limit off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// No CPU progress in the whole process tree for this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_after_secs: Option<u64>,
    /// The slot held for this long, progress or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hold_secs: Option<u64>,
}

/// A tree must gain 1 s of CPU time per this many seconds of `stall_after` to count as
/// progress: 1 s per 10 minutes, a sixth of a percent of one core (ADR 0031).
pub const STALL_SECONDS_PER_CPU_SECOND: u64 = 600;

impl Limits {
    pub fn is_off(&self) -> bool {
        self.stall_after_secs.is_none() && self.max_hold_secs.is_none()
    }

    /// The CPU time the tree must gain since its last progress for a new one: 1 s for
    /// a 10-minute `stall_after`, scaled with the window. Zero, so any change counts,
    /// when there is no stall limit.
    pub fn min_cpu(&self) -> Duration {
        let secs = self.stall_after_secs.unwrap_or(0);
        Duration::from_nanos(secs.saturating_mul(1_000_000_000) / STALL_SECONDS_PER_CPU_SECOND)
    }
}

/// One reading of a process tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// The tree's processes, sorted.
    pub pids: Vec<u32>,
    /// Their CPU time added up, in nanoseconds. (Before ADR 0031 it was the system's
    /// own unit, Mach ticks on Apple silicon; a record from then and a sample now
    /// differ, which only counts as one progress.)
    pub cpu: u64,
    /// Their unique IDs, sorted: the kernel's 64-bit process IDs that are never
    /// reused while the system runs. The next sample uses them to find processes
    /// launchd adopted from the tree. Empty off macOS and in records of kr before #104.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<u64>,
}

impl Sample {
    /// Whether this sample shows progress over `since`: other processes, or at least
    /// `min_cpu` more CPU time. A total that only creeps up is not progress.
    pub fn moved_from(&self, since: &Sample, min_cpu: Duration) -> bool {
        let min = u64::try_from(min_cpu.as_nanos()).unwrap_or(u64::MAX);
        self.pids != since.pids || self.cpu.saturating_sub(since.cpu) >= min.max(1)
    }
}

/// The last time the tree was seen making progress, and what it looked like then.
/// Stored in the slot record so that `kr queue` and waiters can tell how long a holder
/// has been still, even after the kr that started it is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    #[serde(flatten)]
    pub sample: Sample,
    pub at: Timestamp,
}

/// Why a slot was taken back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// No CPU progress for `stall_after`.
    Stall,
    /// Held for `max_hold`.
    MaxHold,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Stall => "stall",
            Reason::MaxHold => "max_hold",
        }
    }
}

/// A limit the holder went over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Over {
    pub reason: Reason,
    pub limit: Duration,
    pub held: Duration,
    pub no_progress: Duration,
}

/// The progress after `sample`: unchanged unless the tree moved since the last
/// progress (see [`Sample::moved_from`]), else a new progress at `now`. Compared with
/// the last progress, not the last sample, so CPU time that creeps up a little each
/// second adds up until it reaches `min_cpu`.
pub fn observe(
    last: Option<&Progress>,
    sample: Sample,
    now: Timestamp,
    min_cpu: Duration,
) -> Progress {
    match last {
        Some(p) if !sample.moved_from(&p.sample, min_cpu) => p.clone(),
        _ => Progress { sample, at: now },
    }
}

/// The limit a holder that took its slot at `started` is over, if any. The hold limit
/// wins when both are reached.
pub fn check(
    limits: &Limits,
    started: Timestamp,
    progress: &Progress,
    now: Timestamp,
) -> Option<Over> {
    let held = since(now, started);
    let no_progress = since(now, progress.at);
    let over = |reason, limit: u64| Over {
        reason,
        limit: Duration::from_secs(limit),
        held,
        no_progress,
    };
    if let Some(max) = limits.max_hold_secs
        && held.as_secs() >= max
    {
        return Some(over(Reason::MaxHold, max));
    }
    if let Some(stall) = limits.stall_after_secs
        && no_progress.as_secs() >= stall
    {
        return Some(over(Reason::Stall, stall));
    }
    None
}

/// How long the tree has made no progress, judged from a stored progress and a fresh
/// sample. A sample that moved from it (see [`Sample::moved_from`]) means progress
/// since the record was written.
pub fn no_progress_for(
    stored: &Progress,
    sample: Option<&Sample>,
    now: Timestamp,
    min_cpu: Duration,
) -> Duration {
    match sample {
        Some(s) if s.moved_from(&stored.sample, min_cpu) => Duration::ZERO,
        _ => since(now, stored.at),
    }
}

fn since(now: Timestamp, then: Timestamp) -> Duration {
    Duration::try_from(now.duration_since(then)).unwrap_or_default()
}

/// Reads process trees.
pub trait Probe {
    /// The tree of process group `pgid`; `None` when it has no processes left. `last`
    /// is the tree as last sampled, to find the processes launchd adopted from it.
    fn sample(&self, pgid: u32, last: Option<&Sample>) -> Option<Sample>;
}

/// The processes of this machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProbe;

impl Probe for SystemProbe {
    /// A process that left the group, and the parent chain too when its parent exited
    /// (`swift test` workers, daemons that call `setsid`), is still found through
    /// launchd: it belongs to the tree when it, or the parent it was forked from, was
    /// in the last sample. The kernel keeps a process's parent unique ID after
    /// adoption. Not found: a process whose parent forked it and exited between two
    /// samples, a second apart, since kr never saw that parent.
    fn sample(&self, pgid: u32, last: Option<&Sample>) -> Option<Sample> {
        let mut pids = sys::group(pgid);
        if let Some(last) = last.filter(|l| !l.ids.is_empty()) {
            let known = |id: u64| last.ids.binary_search(&id).is_ok();
            for adopted in sys::adopted() {
                if (known(adopted.id) || known(adopted.parent_id)) && !pids.contains(&adopted.pid) {
                    pids.push(adopted.pid);
                }
            }
        }
        let mut i = 0;
        while i < pids.len() {
            for child in sys::children(pids[i]) {
                if !pids.contains(&child) {
                    pids.push(child);
                }
            }
            i += 1;
        }
        if pids.is_empty() {
            return None;
        }
        let cpu = pids.iter().filter_map(|p| sys::cpu(*p)).sum();
        pids.sort_unstable();
        let mut ids: Vec<u64> = pids.iter().filter_map(|p| sys::unique_id(*p)).collect();
        ids.sort_unstable();
        Some(Sample { pids, cpu, ids })
    }
}

/// When process `pid` started, as the system reports it: microseconds since the epoch
/// on macOS, clock ticks since boot on Linux. Only compared for equality, to tell a
/// process from a later one that got the same ID. `None` if there is no such process.
pub fn start_time(pid: u32) -> Option<u64> {
    sys::started(pid)
}

/// The processes of a tree with their start times, taken when kr sends SIGTERM, so
/// that SIGKILL later reaches only those that are still the same processes.
pub fn snapshot(pids: &[u32]) -> Vec<(u32, u64)> {
    pids.iter()
        .filter_map(|p| Some((*p, start_time(*p)?)))
        .collect()
}

/// The processes of `snapshot` that still run: same ID, same start time.
pub fn still_running(snapshot: &[(u32, u64)]) -> Vec<u32> {
    snapshot
        .iter()
        .filter(|(pid, started)| start_time(*pid) == Some(*started))
        .map(|(pid, _)| *pid)
        .collect()
}

/// Sends `signal` to process group `group`, if given, and to each of `pids`. Only for
/// the tree of a command kr started: the caller makes sure the group is still the one
/// kr created and the processes are still the ones it sampled.
pub fn signal_tree(group: Option<u32>, pids: &[u32], signal: libc::c_int) {
    let send = |target: libc::pid_t| {
        // SAFETY: plain kill(2).
        unsafe { libc::kill(target, signal) };
    };
    if let Some(group) = group.and_then(|g| libc::pid_t::try_from(g).ok())
        && group > 1
    {
        send(-group);
    }
    for pid in pids {
        if let Ok(pid) = libc::pid_t::try_from(*pid)
            && pid > 1
        {
            send(pid);
        }
    }
}

/// SIGKILL for what is left of a tree kr sent SIGTERM to: the tree sampled again now
/// (`last` as in [`Probe::sample`]), plus the processes of `snapshot` that still run
/// (they may have left the tree). The group itself is signalled only while it has
/// processes, since an empty group's ID can be given to another group.
pub fn kill_rest(probe: &dyn Probe, pgid: u32, last: &Sample, snapshot: &[(u32, u64)]) {
    let mut pids = still_running(snapshot);
    if let Some(s) = probe.sample(pgid, Some(last)) {
        pids.extend(s.pids);
    }
    let group = (!sys::group(pgid).is_empty()).then_some(pgid);
    pids.sort_unstable();
    pids.dedup();
    signal_tree(group, &pids, libc::SIGKILL);
}

/// Ends the tree of a command whose kr is gone, as last sampled: SIGTERM, then SIGKILL
/// to whatever is left after `grace`. The caller has checked that group `pgid` is
/// still the one kr recorded. Returns once the tree has no processes or after the
/// SIGKILL.
pub fn end_tree(probe: &dyn Probe, pgid: u32, last: &Sample, grace: Duration) {
    let snapshot = snapshot(&last.pids);
    signal_tree(Some(pgid), &last.pids, libc::SIGTERM);
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if probe.sample(pgid, Some(last)).is_none() && still_running(&snapshot).is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    kill_rest(probe, pgid, last, &snapshot);
}

#[cfg(target_os = "macos")]
mod sys {
    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PPID_ONLY: u32 = 6;
    /// `PROC_PIDT_BSDINFOWITHUNIQID` from XNU's `sys/proc_info.h` (private in the SDK).
    const PROC_PIDT_BSDINFOWITHUNIQID: libc::c_int = 18;
    const LAUNCHD: u32 = 1;

    /// `struct proc_uniqidentifierinfo`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UniqueIds {
        uuid: [u8; 16],
        unique_id: u64,
        parent_unique_id: u64,
        id_version: i32,
        original_parent_id_version: i32,
        reserved: [u64; 2],
    }

    /// `struct proc_bsdinfowithuniqid`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BsdInfoWithIds {
        bsd: libc::proc_bsdinfo,
        ids: UniqueIds,
    }

    fn info(pid: u32) -> Option<BsdInfoWithIds> {
        // SAFETY: plain data; all zeros is a valid value.
        let mut info: BsdInfoWithIds = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<BsdInfoWithIds>() as libc::c_int;
        // SAFETY: the buffer is a properly sized, writable proc_bsdinfowithuniqid.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                PROC_PIDT_BSDINFOWITHUNIQID,
                0,
                (&mut info as *mut BsdInfoWithIds).cast(),
                size,
            )
        };
        (n == size).then_some(info)
    }

    pub fn unique_id(pid: u32) -> Option<u64> {
        info(pid).map(|i| i.ids.unique_id)
    }

    pub struct Adopted {
        pub pid: u32,
        pub id: u64,
        pub parent_id: u64,
    }

    /// This user's processes whose parent is launchd, with their unique ID and the
    /// unique ID of the process that forked them.
    pub fn adopted() -> Vec<Adopted> {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        list(PROC_PPID_ONLY, LAUNCHD)
            .into_iter()
            .filter_map(|pid| {
                let i = info(pid)?;
                (i.bsd.pbi_uid == uid && i.bsd.pbi_ppid == LAUNCHD).then_some(Adopted {
                    pid,
                    id: i.ids.unique_id,
                    parent_id: i.ids.parent_unique_id,
                })
            })
            .collect()
    }

    fn list(kind: u32, arg: u32) -> Vec<u32> {
        // SAFETY: a null buffer asks for the size needed.
        let bytes = unsafe { libc::proc_listpids(kind, arg, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0 as libc::pid_t; bytes as usize / 4 + 32];
        let size = libc::c_int::try_from(buf.len() * 4).unwrap_or(libc::c_int::MAX);
        // SAFETY: the buffer is writable and `size` bytes long.
        let bytes = unsafe { libc::proc_listpids(kind, arg, buf.as_mut_ptr().cast(), size) };
        if bytes <= 0 {
            return Vec::new();
        }
        buf.truncate(bytes as usize / 4);
        buf.into_iter()
            .filter(|p| *p > 0)
            .filter_map(|p| u32::try_from(p).ok())
            .collect()
    }

    pub fn group(pgid: u32) -> Vec<u32> {
        list(PROC_PGRP_ONLY, pgid)
    }

    pub fn children(pid: u32) -> Vec<u32> {
        list(PROC_PPID_ONLY, pid)
    }

    pub fn started(pid: u32) -> Option<u64> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the buffer is a properly sized, writable proc_bsdinfo.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    pub fn cpu(pid: u32) -> Option<u64> {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: the buffer is a properly sized, writable proc_taskinfo.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        let ticks = u128::from(info.pti_total_user + info.pti_total_system);
        let (numer, denom) = timebase();
        (n == size).then(|| u64::try_from(ticks * numer / denom).unwrap_or(u64::MAX))
    }

    /// `mach_timebase_info_data_t` from `<mach/mach_time.h>`; declared here because
    /// libc's binding is deprecated in favour of a whole crate for one call.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// Mach ticks to nanoseconds: 125/3 on Apple silicon, 1/1 on Intel.
    fn timebase() -> (u128, u128) {
        static TIMEBASE: std::sync::OnceLock<(u128, u128)> = std::sync::OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = Timebase { numer: 0, denom: 0 };
            // SAFETY: writes the struct it is given.
            let ok = unsafe { mach_timebase_info(&mut info) } == 0;
            if ok && info.numer > 0 && info.denom > 0 {
                (u128::from(info.numer), u128::from(info.denom))
            } else {
                (1, 1)
            }
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    //! /proc on Linux, enough for kr's own tests there.

    fn stat(pid: u32) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.rsplit_once(')')?.1;
        Some(rest.split_whitespace().map(str::to_owned).collect())
    }

    fn all() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .map(|d| {
                d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Field `n` of /proc/<pid>/stat, counting from the state as field 0.
    fn field(pid: u32, n: usize) -> Option<u64> {
        stat(pid)?.get(n)?.parse().ok()
    }

    pub fn group(pgid: u32) -> Vec<u32> {
        all()
            .into_iter()
            .filter(|p| field(*p, 2) == Some(u64::from(pgid)))
            .collect()
    }

    pub fn children(pid: u32) -> Vec<u32> {
        all()
            .into_iter()
            .filter(|p| field(*p, 1) == Some(u64::from(pid)))
            .collect()
    }

    /// Linux has no unique process IDs; adopted processes are not followed there.
    pub fn unique_id(_pid: u32) -> Option<u64> {
        None
    }

    pub struct Adopted {
        pub pid: u32,
        pub id: u64,
        pub parent_id: u64,
    }

    pub fn adopted() -> Vec<Adopted> {
        Vec::new()
    }

    /// utime + stime, clock ticks converted to nanoseconds.
    pub fn cpu(pid: u32) -> Option<u64> {
        // SAFETY: plain sysconf(3).
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
            .ok()
            .filter(|h| *h > 0)?;
        Some((field(pid, 11)? + field(pid, 12)?).saturating_mul(1_000_000_000 / hz))
    }

    /// proc(5) field 22, starttime.
    pub fn started(pid: u32) -> Option<u64> {
        field(pid, 19)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + secs).unwrap()
    }

    fn sample(pids: &[u32], cpu: u64) -> Sample {
        Sample {
            pids: pids.to_vec(),
            cpu,
            ids: Vec::new(),
        }
    }

    /// Replays samples taken once a minute from `at(0)`, where the slot was taken.
    fn replay(limits: Limits, samples: &[Sample]) -> Option<(i64, Over)> {
        let mut progress: Option<Progress> = None;
        for (minute, s) in samples.iter().enumerate() {
            let now = at(minute as i64 * 60);
            let p = observe(progress.as_ref(), s.clone(), now, limits.min_cpu());
            if let Some(over) = check(&limits, at(0), &p, now) {
                return Some((minute as i64, over));
            }
            progress = Some(p);
        }
        None
    }

    const STALL_10M: Limits = Limits {
        stall_after_secs: Some(600),
        max_hold_secs: None,
    };

    #[test]
    fn a_tree_that_uses_no_cpu_is_over_the_stall_limit_after_it() {
        // `swift test` blocked on a lock: same processes, same CPU time.
        let samples = vec![sample(&[100, 101], 5_000); 15];
        let (minute, over) = replay(STALL_10M, &samples).unwrap();
        assert_eq!(minute, 10);
        assert_eq!(over.reason, Reason::Stall);
        assert_eq!(over.no_progress, Duration::from_secs(600));
        assert_eq!(over.limit, Duration::from_secs(600));
    }

    #[test]
    fn a_tree_that_keeps_computing_is_never_over() {
        let samples: Vec<Sample> = (0..60).map(|m| sample(&[100], 60 * SECOND * m)).collect();
        assert_eq!(replay(STALL_10M, &samples), None);
    }

    #[test]
    fn new_or_ended_processes_count_as_progress() {
        // A runner whose workers come and go while the runner itself waits.
        let samples: Vec<Sample> = (0..30)
            .map(|m| sample(&[100, 200 + m as u32 % 2], 7))
            .collect();
        assert_eq!(replay(STALL_10M, &samples), None);
    }

    #[test]
    fn the_stall_clock_starts_at_the_last_progress() {
        let mut samples: Vec<Sample> = (0..5).map(|m| sample(&[100], m * SECOND)).collect();
        samples.extend(vec![sample(&[100], 4 * SECOND); 20]);
        let (minute, over) = replay(STALL_10M, &samples).unwrap();
        assert_eq!(minute, 14, "last progress at minute 4");
        assert_eq!(over.held, Duration::from_secs(14 * 60));
    }

    #[test]
    fn max_hold_ends_even_a_busy_tree() {
        let limits = Limits {
            stall_after_secs: Some(600),
            max_hold_secs: Some(30 * 60),
        };
        let samples: Vec<Sample> = (0..60).map(|m| sample(&[100], 60 * SECOND * m)).collect();
        let (minute, over) = replay(limits, &samples).unwrap();
        assert_eq!(minute, 30);
        assert_eq!(over.reason, Reason::MaxHold);
    }

    #[test]
    fn limits_that_are_off_never_end_anything() {
        let samples = vec![sample(&[100], 0); 600];
        assert_eq!(replay(Limits::default(), &samples), None);
    }

    #[test]
    fn a_stored_progress_is_judged_against_a_fresh_sample() {
        let stored = Progress {
            sample: sample(&[100], 9),
            at: at(0),
        };
        let still = sample(&[100], 9);
        let moved = sample(&[100], 10);
        let any = Duration::ZERO;
        assert_eq!(
            no_progress_for(&stored, Some(&still), at(300), any),
            Duration::from_secs(300)
        );
        assert_eq!(
            no_progress_for(&stored, Some(&moved), at(300), any),
            Duration::ZERO
        );
        assert_eq!(
            no_progress_for(&stored, None, at(300), any),
            Duration::from_secs(300)
        );
        // With a CPU threshold, a little more CPU time is not progress.
        assert_eq!(
            no_progress_for(&stored, Some(&moved), at(300), Duration::from_secs(1)),
            Duration::from_secs(300)
        );
    }

    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn the_cpu_threshold_is_one_second_per_ten_minutes_of_stall_limit() {
        assert_eq!(STALL_10M.min_cpu(), Duration::from_secs(1));
        let two_seconds = Limits {
            stall_after_secs: Some(2),
            max_hold_secs: None,
        };
        assert_eq!(
            two_seconds.min_cpu(),
            Duration::from_nanos(2 * SECOND / 600)
        );
        assert_eq!(Limits::default().min_cpu(), Duration::ZERO);
    }

    #[test]
    fn a_wedged_tree_whose_cpu_time_creeps_is_over_the_stall_limit() {
        // #99: swiftpm-testing-helper hung in teardown, CPU time 0:51.17 -> 0:51.33 over
        // about 40 minutes: 4 ms a minute, never quite zero.
        let samples: Vec<Sample> = (0..60)
            .map(|m| sample(&[3034, 8416, 86776], 51_170_000_000 + 4_000_000 * m))
            .collect();
        let (minute, over) = replay(STALL_10M, &samples).unwrap();
        assert_eq!(minute, 10);
        assert_eq!(over.reason, Reason::Stall);
        assert_eq!(over.no_progress, Duration::from_secs(600));
    }

    #[test]
    fn creeping_cpu_adds_up_from_the_last_progress() {
        // 150 ms a minute: the 1 s threshold is reached at minute 7, which is progress;
        // each step alone would never be.
        let samples: Vec<Sample> = (0..60).map(|m| sample(&[100], 150_000_000 * m)).collect();
        assert_eq!(replay(STALL_10M, &samples), None);
    }

    #[test]
    fn a_tree_just_under_the_threshold_per_window_is_over_it() {
        // 90 ms a minute: 0.9 s per 10 minutes.
        let samples: Vec<Sample> = (0..30).map(|m| sample(&[100], 90_000_000 * m)).collect();
        let (minute, over) = replay(STALL_10M, &samples).unwrap();
        assert_eq!(minute, 10);
        assert_eq!(over.reason, Reason::Stall);
    }

    #[test]
    fn a_slow_but_working_tree_is_never_over() {
        // A test run starved by load: 10 s of CPU a minute.
        let samples: Vec<Sample> = (0..60).map(|m| sample(&[100], 10 * SECOND * m)).collect();
        assert_eq!(replay(STALL_10M, &samples), None);
    }

    #[test]
    fn the_system_probe_sees_a_sleeping_child_still_and_its_group_gone_after_it_exits() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id();
        std::thread::sleep(Duration::from_millis(300));
        let first = SystemProbe.sample(pgid, None).unwrap();
        assert_eq!(first.pids, vec![pgid]);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(SystemProbe.sample(pgid, Some(&first)).unwrap(), first);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(SystemProbe.sample(pgid, Some(&first)), None);
    }
}
