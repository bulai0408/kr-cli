//! The record of the command that uses a slot or a pool device, in the lock file of the slot or
//! the device (ADR 0030). It matters once the kr that held the lock is gone.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use kr_process::{RunningCommand, boot, start_time, unique_id};
use serde::Serialize;

/// True if the record in the lock file `path` names a command that still runs. Whoever held
/// the lock may be gone.
pub fn command_is_alive(path: &Path) -> bool {
    let record = std::fs::read(path).ok();
    let command = record.and_then(|r| serde_json::from_slice::<RunningCommand>(&r).ok());
    command.is_some_and(|c| c.runs())
}

/// Keeps the command that uses a slot or a device in the record in its lock file, so that it
/// counts as held while the command runs, also after this kr was killed (#113). `kr lock`
/// has the same in its slot ([`crate::Slot::set_command`]). The command notes itself, before
/// it starts: were it for kr to do, one killed right after the start would leave no record.
#[derive(Debug, Clone)]
pub struct CommandRecord {
    file: Arc<File>,
    /// The holder's record, a JSON object, without a command.
    record: Vec<u8>,
    /// [`boot`] in JSON.
    boot: Vec<u8>,
}

impl CommandRecord {
    /// For the lock file `path`, which this process has locked and in which `holder` is.
    pub fn new(path: &Path, holder: &impl Serialize) -> Result<Self> {
        let mut record = serde_json::to_value(holder)?;
        let object = record.as_object_mut().context("a holder is an object")?;
        for field in RunningCommand::FIELDS {
            object.remove(field);
        }
        let file = OpenOptions::new().write(true).open(path);
        Ok(Self {
            file: Arc::new(file.with_context(|| format!("cannot open {}", path.display()))?),
            record: serde_json::to_vec(&record)?,
            boot: serde_json::to_vec(&boot())?,
        })
    }

    /// Notes that this process runs now, and leads its process group. Safe between fork and
    /// exec: it neither allocates nor locks, as long as [`start_time`] and [`unique_id`]
    /// do not. Each is one system call on macOS; on Linux, where only kr's own tests run,
    /// the first reads /proc and allocates. Says nothing when it fails, as nobody could hear.
    pub fn note_this_process(&self) {
        let pid = std::process::id();
        let (mut a, mut b, mut c) = ([0; 20], [0; 20], [0; 20]);
        // The rest of the object without its brace.
        let rest = &self.record[1..];
        let parts: [&[u8]; 10] = [
            b"{\"child_pid\":",
            digits(u64::from(pid), &mut a),
            b",\"child_started\":",
            start_time(pid).map_or(b"null", |started| digits(started, &mut b)),
            b",\"child_id\":",
            unique_id(pid).map_or(b"null", |id| digits(id, &mut c)),
            b",\"child_boot\":",
            &self.boot,
            if rest == b"}" { b"" } else { b"," },
            rest,
        ];
        let iov = parts.map(|part| libc::iovec {
            iov_base: part.as_ptr().cast_mut().cast(),
            iov_len: part.len(),
        });
        // In one go and longer than what was there, so whoever reads it finds all of it.
        let fd = self.file.as_raw_fd();
        // SAFETY: the parts outlive the call.
        let written = unsafe { libc::pwritev(fd, iov.as_ptr(), iov.len() as libc::c_int, 0) };
        if written > 0 {
            // SAFETY: plain ftruncate(2).
            unsafe { libc::ftruncate(fd, written as libc::off_t) };
        }
    }

    /// Notes that the command is gone.
    pub fn note_the_end(&self) -> Result<()> {
        self.file.write_all_at(&self.record, 0)?;
        Ok(self.file.set_len(self.record.len() as u64)?)
    }
}

/// `n` in decimal, written into `buffer`.
fn digits(mut n: u64, buffer: &mut [u8; 20]) -> &[u8] {
    let mut at = buffer.len();
    loop {
        at -= 1;
        buffer[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return &buffer[at..];
        }
    }
}
