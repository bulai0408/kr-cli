use std::fmt;
use std::fs::File;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A locked file that stands for a slot or a device. It counts the commands started for it, and
/// [`Self::release`], the only way to unlock it, refuses while one of them is not collected,
/// whoever asks. If that never changes, the file stays locked until kr itself ends.
///
/// Clones are the same lock.
#[derive(Clone)]
pub struct Lock(Arc<Inner>);

struct Inner {
    /// Closing it unlocks it too, so that is up to [`Inner::drop`].
    file: ManuallyDrop<File>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Started and not collected (yet).
    commands: usize,
    /// Processes of these that outlived SIGKILL.
    left: Vec<u32>,
    released: bool,
}

/// Commands that had the lock are not all collected, so it is not given back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uncollected {
    /// The processes that outlived SIGKILL. Empty if a command simply still runs.
    pub left: Vec<u32>,
}

impl fmt::Display for Uncollected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.left.is_empty() {
            return f.write_str("a command that uses it has not ended");
        }
        let pids: Vec<String> = self.left.iter().map(u32::to_string).collect();
        let (noun, verb) = match pids.len() {
            1 => ("process", "is"),
            _ => ("processes", "are"),
        };
        let pids = pids.join(", ");
        write!(
            f,
            "{noun} {pids} of its command {verb} still there after SIGKILL"
        )
    }
}

impl std::error::Error for Uncollected {}

impl Lock {
    /// Takes over a file that is locked already.
    pub fn new(file: File) -> Self {
        Self(Arc::new(Inner {
            file: ManuallyDrop::new(file),
            state: Mutex::default(),
        }))
    }

    /// Whether it could be given back now.
    pub fn check(&self) -> Result<(), Uncollected> {
        self.0.state().check()
    }

    /// Unlocks the file, after `last` did what only the holder may do. From the moment `last`
    /// runs, no command can be started for it any more. Returns what `last` does, and `None`
    /// from the second time on, when there is nothing left to do.
    pub fn release<T>(&self, last: impl FnOnce(&File) -> T) -> Result<Option<T>, Uncollected> {
        let mut state = self.0.state();
        if state.released {
            return Ok(None);
        }
        state.check()?;
        state.released = true;
        let done = last(&self.0.file);
        // Should it fail, closing the file does the same, soon.
        let _ = self.0.file.unlock();
        Ok(Some(done))
    }
}

impl State {
    fn check(&self) -> Result<(), Uncollected> {
        match self.commands {
            0 => Ok(()),
            _ => Err(Uncollected {
                left: self.left.clone(),
            }),
        }
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        // A panic in `last` leaves nothing half done here.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.state().check().is_ok() {
            // SAFETY: nobody uses it after this.
            unsafe { ManuallyDrop::drop(&mut self.file) };
        }
    }
}

impl fmt::Debug for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Lock").field(&self.0.file).finish()
    }
}

impl PartialEq for Lock {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Lock {}

/// The locks one command was started for. Counts as not collected until [`Self::collected`],
/// also when it is dropped before.
#[derive(Debug)]
pub(crate) struct Carried(Vec<Lock>);

impl Carried {
    /// To be called before the command starts. Refused if a lock is given back already, or had
    /// a command that could not be ended: what is left of it may still use the device.
    pub(crate) fn start(locks: &[Lock]) -> Result<Self, String> {
        let mut carried = Self(Vec::with_capacity(locks.len()));
        for lock in locks {
            let mut state = lock.0.state();
            let refused = match (state.released, state.left.is_empty()) {
                (true, _) => Some("what it was to use is given back already".to_owned()),
                (_, false) => state.check().err().map(|e| e.to_string()),
                _ => None,
            };
            if let Some(why) = refused {
                drop(state);
                carried.collected();
                return Err(why);
            }
            state.commands += 1;
            drop(state);
            carried.0.push(lock.clone());
        }
        Ok(carried)
    }

    pub(crate) fn collected(self) {
        for lock in &self.0 {
            lock.0.state().commands -= 1;
        }
    }

    /// These outlived SIGKILL.
    pub(crate) fn left(self, pids: &[u32]) {
        for lock in &self.0 {
            lock.0.state().left.extend(pids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A locked file, and whether somebody else could lock it.
    fn locked(name: &str) -> (Lock, impl Fn() -> bool) {
        let name = format!("kr-process-{name}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let file = File::create(&path).unwrap();
        file.lock().unwrap();
        let other = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let is_free = move || match other.try_lock() {
            Ok(()) => {
                other.unlock().unwrap();
                true
            }
            Err(_) => false,
        };
        (Lock::new(file), is_free)
    }

    #[test]
    fn a_lock_is_given_back_only_once_every_command_is_collected() {
        let (lock, is_free) = locked("count");
        let first = Carried::start(std::slice::from_ref(&lock)).unwrap();
        let second = Carried::start(std::slice::from_ref(&lock)).unwrap();
        first.collected();
        let refused = lock.release(|_| panic!("nothing is given back"));
        assert_eq!(refused, Err::<Option<()>, _>(Uncollected { left: vec![] }));
        assert!(!is_free());
        second.collected();
        let mut did = 0;
        lock.release(|_| {
            assert!(!is_free(), "the last things happen under the lock");
            did += 1;
        })
        .unwrap();
        assert!(is_free());
        lock.release(|_| did += 1).unwrap();
        assert_eq!(did, 1);
        // Too late for a command.
        assert!(Carried::start(&[lock]).is_err());
    }

    #[test]
    fn a_lock_whose_command_outlived_sigkill_stays_locked_even_when_dropped() {
        let (lock, is_free) = locked("left");
        let (other, other_is_free) = locked("left-other");
        let locks = std::slice::from_ref(&lock);
        Carried::start(locks).unwrap().left(&[7, 8]);
        let refused = lock.check().unwrap_err();
        assert_eq!(
            refused.to_string(),
            "processes 7, 8 of its command are still there after SIGKILL"
        );
        // Nothing is started for it any more, and the others are not held up by the attempt.
        let both = [other.clone(), lock.clone()];
        assert!(Carried::start(&both).is_err());
        drop(both);
        other.release(|_| {}).unwrap();
        assert!(other_is_free());
        drop(lock);
        assert!(!is_free());
    }

    #[test]
    fn a_dropped_lock_is_free_if_its_commands_are_collected() {
        let (lock, is_free) = locked("drop");
        Carried::start(std::slice::from_ref(&lock))
            .unwrap()
            .collected();
        drop(lock);
        assert!(is_free());
    }
}
