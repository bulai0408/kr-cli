use std::io::{self, PipeReader, Read};
use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::time::Duration;

/// No pipe holds more than this (XNU's `BIG_PIPE_SIZE`, Linux's default).
const FULL: usize = 64 * 1024;

/// What a command writes to stdout and stderr. It is read while the command runs, so that it
/// never waits for a full pipe. Nobody waits for the end of the pipes: whatever the command
/// leaves in the background may hold them for as long as it likes.
pub(crate) struct Pipes([(Option<PipeReader>, Vec<u8>); 2]);

impl Pipes {
    /// With the ends for the command.
    pub fn new() -> io::Result<(Self, Stdio, Stdio)> {
        let ((out, to_out), (err, to_err)) = (io::pipe()?, io::pipe()?);
        let pipes = [out, err].map(|pipe| (Some(pipe), Vec::new()));
        Ok((Self(pipes), to_out.into(), to_err.into()))
    }

    /// Waits up to `most` for something to read, and reads what is there. False if nothing came,
    /// not even the end of a pipe: that comes just before the command is over.
    pub fn read(&mut self, most: Duration) -> io::Result<bool> {
        if self.0.iter().all(|(pipe, _)| pipe.is_none()) {
            std::thread::sleep(most);
            return Ok(false);
        }
        let mut ready = self.0.each_ref().map(|(pipe, _)| libc::pollfd {
            // Those below 0 are passed over.
            fd: pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        });
        let most = libc::c_int::try_from(most.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: the array has two writable entries.
        while unsafe { libc::poll(ready.as_mut_ptr(), 2, most) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        let mut came = false;
        let mut buffer = [0; FULL];
        for ((pipe, text), ready) in self.0.iter_mut().zip(ready) {
            let Some(from) = pipe.as_mut().filter(|_| ready.revents != 0) else {
                continue;
            };
            // Does not wait: there is something, or this is the end.
            match from.read(&mut buffer)? {
                0 => *pipe = None,
                n => text.extend_from_slice(&buffer[..n]),
            }
            came = true;
        }
        Ok(came)
    }

    /// All that the command wrote, once it is over. What is left of that is in the pipes and
    /// comes with one more read. What the background writes after that does not matter.
    pub fn finish(mut self) -> io::Result<[String; 2]> {
        self.read(Duration::ZERO)?;
        Ok(self
            .0
            .map(|(_, text)| String::from_utf8_lossy(&text).into_owned()))
    }
}
