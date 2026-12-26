//! The stop signals (SIGINT, SIGTERM, SIGHUP) that kr itself receives. There is one state for
//! all of kr, so that every command and every wait follows the same rules (ADR 0036 §3).

use std::io;
use std::mem::MaybeUninit;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

/// A signal this long after the first one is a second one: whoever sent it does not want to wait.
/// Before that it is the same one again. When a whole tree is told to stop, a kr in it gets a
/// signal from the caller and another that the outer kr passes on.
const AGAIN_AFTER: Duration = Duration::from_secs(1);

/// The first signal; 0 if none.
static SIGNAL: AtomicI32 = AtomicI32::new(0);
/// When it came, by [`now`]; 0 if it did not.
static CAME: AtomicU64 = AtomicU64::new(0);
static AGAIN: AtomicBool = AtomicBool::new(false);

/// From now on SIGINT, SIGTERM and SIGHUP no longer kill kr. They are noted, and every
/// [`crate::OwnChild`] that follows them hears of it. Idempotent.
pub fn catch() -> io::Result<()> {
    static CAUGHT: OnceLock<Result<(), String>> = OnceLock::new();
    let caught = CAUGHT.get_or_init(|| {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            // SAFETY: `note` only uses atomics and clock_gettime(2), which are
            // async-signal-safe.
            unsafe { signal_hook::low_level::register(signal, move || note(signal)) }
                .map_err(|e| format!("cannot catch signal {signal}: {e}"))?;
        }
        Ok(())
    });
    caught.clone().map_err(io::Error::other)
}

fn note(signal: i32) {
    let now = now();
    let is_first = SIGNAL.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    if is_first.is_ok() {
        CAME.store(now, Ordering::SeqCst);
    } else if since_first(now).is_some_and(|since| since >= AGAIN_AFTER) {
        AGAIN.store(true, Ordering::SeqCst);
    }
}

/// The first stop signal kr received, if any.
pub fn signal() -> Option<i32> {
    Some(SIGNAL.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// How long ago that was.
pub fn since() -> Option<Duration> {
    since_first(now())
}

/// Whether there was a second one.
pub(crate) fn again() -> bool {
    AGAIN.load(Ordering::SeqCst)
}

fn since_first(now: u64) -> Option<Duration> {
    let came = Some(CAME.load(Ordering::SeqCst)).filter(|came| *came != 0);
    came.map(|came| Duration::from_nanos(now.saturating_sub(came)))
}

/// Nanoseconds of a clock that only goes forward. Not `Instant`, which promises nothing about
/// signal handlers.
fn now() -> u64 {
    let mut time = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: the buffer is a writable timespec, and all zeros is a valid one.
    let time = unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr());
        time.assume_init()
    };
    (time.tv_sec as u64) * 1_000_000_000 + time.tv_nsec as u64
}
