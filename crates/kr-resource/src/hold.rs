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
//! the slot has been held for `max_hold`, the kr that started the command ends the tree,
//! and the slot goes back. No other kr ever does (ADR 0036).
//!
//! The decision is a pure function of samples ([`observe`], [`check`]), so tests replay
//! recorded samples; [`kr_process`] reads the real processes.

use std::time::Duration;

use jiff::Timestamp;
use kr_process::Sample;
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

/// The last time the tree was seen making progress, and what it looked like then.
/// Stored in the slot record so that `kr queue` can tell how long a holder has been still,
/// even after the kr that started it is gone.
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
}
