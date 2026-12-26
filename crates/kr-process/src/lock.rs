use std::collections::BTreeSet;
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Seek, SeekFrom};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::sys;

/// A slot or a device that this kr has, by two locked files (ADR 0036):
///
/// - `<name>.lock`: every command started for it carries this lock too, so it stays held while
///   one of them is there, even if kr is killed. Whoever has it has the slot.
/// - `<name>.kr`: only kr has it, no command ever does. Held `.lock`, free `.kr`: kr is gone and
///   its command is not ([`look`]).
///
/// It counts the commands started for it, and [`Self::release`], the only way to unlock it,
/// refuses while one of them is not collected, whoever asks. If that never changes, the files
/// stay locked until kr itself ends. Unlocking takes it from all that carry it, also from what a
/// command left in the background.
///
/// Clones are the same lock.
#[derive(Clone)]
pub struct Lock(Arc<Inner>);

struct Inner {
    path: PathBuf,
    hold_id: u64,
    /// `<name>.lock`. Read-only, so that no command can write to it by mistake. Closing the two
    /// is up to [`Inner::drop`].
    carried: ManuallyDrop<File>,
    /// `<name>.kr`.
    own: ManuallyDrop<File>,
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

/// Which file is at the path of a [`Lock`]. Somebody can delete the state directory while kr
/// runs, and others start over in a new one (#153).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtPath {
    /// The one this kr has locked.
    Mine,
    Nothing,
    /// Another one, or nobody can tell: what is next to it may be somebody else's.
    Another,
}

/// What one look at a pair of lock files says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Free,
    Held,
    /// Held, but not by a kr. One look can be wrong about that: see [`Looks`].
    WithoutKr,
}

/// Tells the holds that have really lost their kr from those that only look so: a kr that ends
/// closes its files one by one, and the look at the second file may already see the next holder.
/// So it takes two looks, a moment apart, that find the same hold ID on record, read before the
/// look.
#[derive(Debug, Default)]
pub struct Looks(BTreeSet<u64>);

impl Looks {
    /// `without_kr`: the holds that seem to have no kr now. Returns those that did the last time
    /// too.
    pub fn again(&mut self, without_kr: BTreeSet<u64>) -> BTreeSet<u64> {
        let both = &self.0 & &without_kr;
        self.0 = without_kr;
        both
    }
}

/// `<name>.kr` for `<name>.lock`.
fn of_kr(path: &Path) -> PathBuf {
    path.with_extension("kr")
}

/// `<name>.json` for `<name>.lock`: what its holder wrote about itself.
pub fn record_of(path: &Path) -> PathBuf {
    path.with_extension("json")
}

/// Whether the slot or device with the lock file `path` is taken.
pub fn look(path: &Path) -> io::Result<Seen> {
    // Shared, so that those looking at the same time do not take each other for a holder.
    let is_free = |path: &Path| match File::open(path) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => Ok(Some(true)),
            Err(TryLockError::WouldBlock) => Ok(Some(false)),
            Err(TryLockError::Error(e)) => Err(e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    if is_free(path)?.unwrap_or(true) {
        return Ok(Seen::Free);
    }
    Ok(match is_free(&of_kr(path))? {
        Some(true) => Seen::WithoutKr,
        // Without the file nobody can tell.
        Some(false) | None => Seen::Held,
    })
}

/// A process that has the lock of a slot or device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carrier {
    pid: u32,
    name: String,
}

impl Carrier {
    /// To show at once. A moment later it may be somebody else's.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Of its program.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// The processes that carry the lock at `path` since it was taken as `hold_id`. Not those that
/// only look at it, nor what an earlier command left. Empty if the system does not say.
pub fn carriers(path: &Path, hold_id: u64) -> Vec<Carrier> {
    let Ok(file) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let pids = sys::with_file_at(file.dev(), file.ino(), hold_id).into_iter();
    let named = pids.filter_map(|pid| Some((pid, sys::name(pid)?)));
    named.map(|(pid, name)| Carrier { pid, name }).collect()
}

/// Anything but 0, where the files of those stand that only look. Up to 2^53, so that every
/// JSON reader gets it right.
fn new_hold_id() -> io::Result<u64> {
    let mut bytes = [0; 8];
    // SAFETY: the buffer is writable and 8 bytes long.
    match unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } {
        0 => Ok((u64::from_ne_bytes(bytes) >> 11).max(1)),
        _ => Err(io::Error::last_os_error()),
    }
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
    /// Takes the slot or device with the lock file `path`, `<name>.lock`. `None` if somebody has
    /// it, or looks at it this very moment. Never waits.
    pub fn try_take(path: &Path) -> io::Result<Option<Self>> {
        let lock = |path: &Path| -> io::Result<Option<File>> {
            let mut options = OpenOptions::new();
            // std creates only files it can write to.
            let file = options.read(true).custom_flags(libc::O_CREAT).open(path)?;
            match file.try_lock() {
                Ok(()) => Ok(Some(file)),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(e)) => Err(e),
            }
        };
        // First: whoever finds the other one held knows from this whether its kr is there.
        let Some(own) = lock(&of_kr(path))? else {
            return Ok(None);
        };
        let Some(mut carried) = lock(path)? else {
            return Ok(None);
        };
        let hold_id = new_hold_id()?;
        // All that carry the lock share the position, and others can see it ([`carriers`]).
        carried.seek(SeekFrom::Start(hold_id))?;
        Ok(Some(Self(Arc::new(Inner {
            path: path.to_owned(),
            hold_id,
            carried: ManuallyDrop::new(carried),
            own: ManuallyDrop::new(own),
            state: Mutex::default(),
        }))))
    }

    /// Random, and new each time a slot or device is taken: names this hold.
    pub fn hold_id(&self) -> u64 {
        self.0.hold_id
    }

    /// To look at before doing anything about the slot or device that others would notice.
    pub fn at_path(&self) -> AtPath {
        let id = |m: &std::fs::Metadata| (m.dev(), m.ino());
        match (std::fs::metadata(&self.0.path), self.0.carried.metadata()) {
            (Ok(there), Ok(mine)) if id(&there) == id(&mine) => AtPath::Mine,
            (Err(e), _) if e.kind() == io::ErrorKind::NotFound => AtPath::Nothing,
            _ => AtPath::Another,
        }
    }

    /// Replaces the record of the slot or device, `<name>.json`, as a whole: a reader finds a
    /// whole one or none. Does nothing once the lock file at the path is not this one: the record
    /// there is somebody else's, or nobody's.
    pub fn write_record(&self, record: &[u8]) -> io::Result<()> {
        if self.at_path() != AtPath::Mine {
            return Ok(());
        }
        let tmp = self.0.path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, record);
        let written = written.and_then(|()| std::fs::rename(&tmp, record_of(&self.0.path)));
        let what = |e: io::Error| format!("failed to write {}: {e}", tmp.display());
        written.map_err(|e| io::Error::new(e.kind(), what(e)))
    }

    /// Removes the record under the same condition.
    pub fn remove_record(&self) {
        if self.at_path() == AtPath::Mine {
            let _ = std::fs::remove_file(record_of(&self.0.path));
        }
    }

    /// Whether it could be given back now.
    pub fn check(&self) -> Result<(), Uncollected> {
        self.0.state().check()
    }

    /// Unlocks the files, after `last` did what only the holder may do. From the moment `last`
    /// runs, no command can be started for it any more. Returns what `last` does, and `None`
    /// from the second time on, when there is nothing left to do.
    pub fn release<T>(&self, last: impl FnOnce() -> T) -> Result<Option<T>, Uncollected> {
        let mut state = self.0.state();
        if state.released {
            return Ok(None);
        }
        state.check()?;
        state.released = true;
        let done = last();
        self.0.unlock();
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

    /// Closing them would not do: what a command left in the background may carry the lock.
    fn unlock(&self) {
        // The other way round than they were taken. These fail only for files that cannot be
        // locked at all.
        let _ = self.carried.unlock();
        let _ = self.own.unlock();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.state().check().is_ok() {
            self.unlock();
            // SAFETY: nobody uses them after this.
            unsafe {
                ManuallyDrop::drop(&mut self.carried);
                ManuallyDrop::drop(&mut self.own);
            }
        }
    }
}

impl fmt::Debug for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Lock").field(&self.0.path).finish()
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

    /// What the command must have open, valid as long as this is there.
    pub(crate) fn files(&self) -> Vec<RawFd> {
        let files = self.0.iter().map(|lock| lock.0.carried.as_raw_fd());
        files.collect()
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

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Temp {
        fn new(name: &str) -> Self {
            let name = format!("kr-process-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("slot-1.lock")
        }

        fn take(&self) -> Option<Lock> {
            Lock::try_take(&self.path()).unwrap()
        }
    }

    /// A lock, and whether it is free.
    fn locked(name: &str) -> (Lock, impl Fn() -> bool) {
        let dir = Temp::new(name);
        let lock = dir.take().unwrap();
        (lock, move || look(&dir.path()).unwrap() == Seen::Free)
    }

    #[test]
    fn one_at_a_time_has_it_and_each_with_an_id_of_its_own() {
        let dir = Temp::new("take");
        assert_eq!(look(&dir.path()).unwrap(), Seen::Free, "no file yet");
        let first = dir.take().unwrap();
        assert!(dir.take().is_none());
        assert_eq!(look(&dir.path()).unwrap(), Seen::Held);
        let id = first.hold_id();
        assert!((1..1 << 53).contains(&id));
        drop(first);
        assert_eq!(look(&dir.path()).unwrap(), Seen::Free);
        assert_ne!(dir.take().unwrap().hold_id(), id);
    }

    #[test]
    fn a_held_lock_whose_kr_file_is_free_is_held_without_a_kr() {
        let dir = Temp::new("without");
        let command = File::create(dir.path()).unwrap();
        command.lock().unwrap();
        // Nobody can tell without the other file.
        assert_eq!(look(&dir.path()).unwrap(), Seen::Held);
        assert!(dir.take().is_none());
        assert_eq!(look(&dir.path()).unwrap(), Seen::WithoutKr);
        command.unlock().unwrap();
        assert!(dir.take().is_some());
    }

    #[test]
    fn a_lock_knows_whether_its_file_is_still_at_its_path() {
        let dir = Temp::new("path");
        let lock = dir.take().unwrap();
        assert_eq!(lock.at_path(), AtPath::Mine);
        std::fs::remove_dir_all(&dir.0).unwrap();
        assert_eq!(lock.at_path(), AtPath::Nothing);
        std::fs::create_dir(&dir.0).unwrap();
        let next = dir.take().unwrap();
        assert_eq!(lock.at_path(), AtPath::Another);
        lock.release(|| {}).unwrap();
        assert_eq!(next.at_path(), AtPath::Mine);
        assert_eq!(look(&dir.path()).unwrap(), Seen::Held);
    }

    #[test]
    fn a_lock_is_given_back_only_once_every_command_is_collected() {
        let (lock, is_free) = locked("count");
        let first = Carried::start(std::slice::from_ref(&lock)).unwrap();
        let second = Carried::start(std::slice::from_ref(&lock)).unwrap();
        first.collected();
        let refused = lock.release(|| panic!("nothing is given back"));
        assert_eq!(refused, Err::<Option<()>, _>(Uncollected { left: vec![] }));
        assert!(!is_free());
        second.collected();
        let mut did = 0;
        lock.release(|| {
            assert!(!is_free(), "the last things happen under the lock");
            did += 1;
        })
        .unwrap();
        assert!(is_free());
        lock.release(|| did += 1).unwrap();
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
        other.release(|| {}).unwrap();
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
