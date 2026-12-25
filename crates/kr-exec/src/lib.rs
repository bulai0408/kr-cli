//! Command execution for every external tool kr calls (ADR 0008).
//!
//! Production code takes a `&dyn Runner`; tests pass a [`ReplayRunner`] loaded with
//! real outputs recorded from xcodebuild, simctl and friends.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kr_process::OwnChild;
use serde::{Deserialize, Serialize};

/// An external command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Hard limit for [`Runner::run_logged`]: the process group is terminated after it.
    pub timeout: Option<Duration>,
    /// Cleanup must run even after kr received a stop signal.
    pub cleanup: bool,
}

impl Command {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            timeout: None,
            cleanup: false,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// What a finished command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Exit code; `None` when the process was killed by a signal.
    pub status: Option<i32>,
    /// For [`Runner::run_logged`] on a real process: the tail of the combined log.
    pub stdout: String,
    pub stderr: String,
    /// The command ran past its timeout and was killed.
    pub timed_out: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

/// A long-running child process started or finished (see [`set_spawn_observer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spawn {
    /// Started; the PID also names its process group.
    Started(u32),
    Finished(u32),
}

type Observer = Arc<dyn Fn(Spawn) + Send + Sync>;
static SPAWN_OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

/// Sets the process-wide function told about long-running children (logged runs and
/// commands kr runs under a slot). kr uses it to keep lock owner records pointing at
/// the process that actually does the work.
pub fn set_spawn_observer(observer: impl Fn(Spawn) + Send + Sync + 'static) {
    *SPAWN_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(observer));
}

/// What happens around the children one thread starts.
#[derive(Clone)]
struct Around {
    in_child: Arc<dyn Fn() + Send + Sync>,
    ended: Rc<dyn Fn()>,
}

thread_local! {
    static AROUND: RefCell<Vec<Around>> = const { RefCell::new(Vec::new()) };
}

/// See [`around_children_here`].
#[must_use]
pub struct AroundChildren(PhantomData<Rc<()>>);

/// Until the returned value is dropped, `in_child` runs in each long-running child this
/// thread starts, before the child becomes the command, and `ended` here once it is gone.
/// So whatever `in_child` notes is there as soon as the command is, whenever kr is killed.
///
/// # Safety
/// `in_child` runs between fork and exec (see [`CommandExt::pre_exec`]): it may only do what
/// is safe in a signal handler, so it must not allocate or lock.
pub unsafe fn around_children_here(
    in_child: impl Fn() + Send + Sync + 'static,
    ended: impl Fn() + 'static,
) -> AroundChildren {
    let around = Around {
        in_child: Arc::new(in_child),
        ended: Rc::new(ended),
    };
    AROUND.with_borrow_mut(|here| here.push(around));
    AroundChildren(PhantomData)
}

impl Drop for AroundChildren {
    fn drop(&mut self) {
        AROUND.with_borrow_mut(Vec::pop);
    }
}

/// Starts a long-running child and tells everyone who wants to know. Whoever starts one this
/// way calls [`notify_spawn`] when it has finished.
///
/// It leads a new process group.
pub fn spawn(command: &mut std::process::Command) -> std::io::Result<OwnChild> {
    for around in AROUND.with_borrow(Clone::clone) {
        // SAFETY: as `around_children_here` asks for.
        unsafe {
            command.pre_exec(move || {
                (around.in_child)();
                Ok(())
            });
        }
    }
    let child = OwnChild::spawn(command)?;
    notify_spawn(Spawn::Started(child.id()));
    Ok(child)
}

/// Tells the observer, if any, about a child, and this thread that one is gone.
pub fn notify_spawn(event: Spawn) {
    if let Spawn::Finished(_) = event {
        for around in AROUND.with_borrow(Clone::clone) {
            (around.ended)();
        }
    }
    let observer = SPAWN_OBSERVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(observer) = observer {
        observer(event);
    }
}

/// The first stop signal (SIGINT, SIGTERM, SIGHUP) kr received; 0 if none.
static STOP: AtomicUsize = AtomicUsize::new(0);
static CATCH: Once = Once::new();

/// From now on, SIGINT, SIGTERM and SIGHUP no longer kill kr: they are recorded, passed
/// on to the command that is running, and every later logged command fails at once
/// instead of starting. Callers check [`stop_signal`] to wind down. Idempotent.
pub fn catch_stop_signals() -> Result<()> {
    let mut result = Ok(());
    CATCH.call_once(|| {
        for signal in [
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
        ] {
            // SAFETY: the action only does an atomic compare-and-swap, which is
            // async-signal-safe.
            let registered = unsafe {
                signal_hook::low_level::register(signal, move || {
                    let _ = STOP.compare_exchange(
                        0,
                        signal as usize,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                })
            };
            if let Err(e) = registered {
                result = Err(e.into());
                return;
            }
        }
    });
    result
}

/// The stop signal kr received, if any (see [`catch_stop_signals`]).
pub fn stop_signal() -> Option<i32> {
    match STOP.load(Ordering::SeqCst) {
        0 => None,
        signal => i32::try_from(signal).ok(),
    }
}

fn interrupted_err(cmd: &Command, signal: i32, log: Option<&Path>) -> anyhow::Error {
    match log {
        Some(log) => anyhow::anyhow!(
            "`{cmd}` was interrupted (signal {signal}); its log is {}",
            log.display()
        ),
        None => anyhow::anyhow!("`{cmd}` was interrupted (signal {signal})"),
    }
}

/// How much of a logged run's output is kept in memory.
pub const TAIL_BYTES: u64 = 64 * 1024;
/// After a timeout: time between SIGTERM and SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(5);

/// Runs external commands. Every call to an external tool goes through this trait.
pub trait Runner: Send + Sync {
    fn run(&self, cmd: &Command) -> Result<Output>;

    /// Starts an owned background process group, streaming its output to `log`.
    fn start(&self, _cmd: &Command, _log: &Path) -> Result<Box<dyn Background>> {
        bail!("this command runner does not support background processes")
    }

    /// Runs a long command (e.g. xcodebuild) with stdout and stderr streamed into
    /// `log`, honouring `cmd.timeout`. Only a tail of the output is kept in memory.
    fn run_logged(&self, cmd: &Command, log: &Path) -> Result<Output> {
        let out = self.run(cmd)?;
        write_log(log, &[out.stdout.as_bytes(), out.stderr.as_bytes()])?;
        // Same shape as a real logged run: only the tail of the combined output.
        Ok(Output {
            stdout: tail(log)?,
            stderr: String::new(),
            ..out
        })
    }
}

/// An owned dependency process group. Dropping it must terminate its descendants.
pub trait Background: Send {
    fn exited(&mut self) -> Result<bool>;
    fn stop(&mut self) -> Result<()>;
}

struct ProcessGroup {
    /// `None` once it was stopped and reaped.
    child: Option<OwnChild>,
}

impl Background for ProcessGroup {
    fn exited(&mut self) -> Result<bool> {
        self.child
            .as_ref()
            .map_or(Ok(true), |c| Ok(c.has_exited()?))
    }

    fn stop(&mut self) -> Result<()> {
        let Some(child) = self.child.take() else {
            return Ok(());
        };
        // Reaped last: until then the group is its own, also after the leader ended.
        child.signal_group(libc::SIGTERM);
        let started = Instant::now();
        while started.elapsed() < KILL_GRACE && child.group_runs() {
            std::thread::sleep(Duration::from_millis(50));
        }
        child.signal_group(libc::SIGKILL);
        child.reap()?;
        Ok(())
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct ReplayedBackground {
    exited: bool,
}
impl Background for ReplayedBackground {
    fn exited(&mut self) -> Result<bool> {
        Ok(self.exited)
    }
    fn stop(&mut self) -> Result<()> {
        self.exited = true;
        Ok(())
    }
}

fn write_log(log: &Path, parts: &[&[u8]]) -> Result<()> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file =
        File::create(log).with_context(|| format!("failed to create {}", log.display()))?;
    for part in parts {
        file.write_all(part)?;
    }
    Ok(())
}

fn tail(log: &Path) -> Result<String> {
    let mut file = File::open(log)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Runs commands for real and captures their output.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealRunner;

impl Runner for RealRunner {
    fn start(&self, cmd: &Command, log: &Path) -> Result<Box<dyn Background>> {
        catch_stop_signals()?;
        if let Some(signal) = stop_signal() {
            return Err(interrupted_err(cmd, signal, Some(log)));
        }
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = File::create(log)?;
        let mut command = std::process::Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .envs(cmd.env.iter().cloned())
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        let child =
            OwnChild::spawn(&mut command).with_context(|| format!("failed to start `{cmd}`"))?;
        Ok(Box::new(ProcessGroup { child: Some(child) }))
    }
    fn run(&self, cmd: &Command) -> Result<Output> {
        let mut command = std::process::Command::new(&cmd.program);
        command.args(&cmd.args).envs(cmd.env.iter().cloned());
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        let out = command
            .output()
            .with_context(|| format!("failed to start `{cmd}`"))?;
        Ok(Output {
            status: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            timed_out: false,
        })
    }

    /// The command leads its own process group, so a timeout or a forwarded signal
    /// reaches everything it started. A stop signal sent to kr (see
    /// [`catch_stop_signals`]) is passed on, and the call returns an error once the
    /// command has stopped; after one, logged commands no longer start.
    fn run_logged(&self, cmd: &Command, log: &Path) -> Result<Output> {
        catch_stop_signals()?;
        if let Some(signal) = stop_signal().filter(|_| !cmd.cleanup) {
            return Err(interrupted_err(cmd, signal, None));
        }
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file =
            File::create(log).with_context(|| format!("failed to create {}", log.display()))?;
        let mut command = std::process::Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .envs(cmd.env.iter().cloned())
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        let child = spawn(&mut command).with_context(|| format!("failed to start `{cmd}`"))?;
        let deadline = cmd.timeout.map(|t| Instant::now() + t);
        let mut terminated_at: Option<Instant> = None;
        let mut interrupted = None;
        while !child.has_exited()? {
            if let (None, Some(signal)) = (interrupted, stop_signal().filter(|_| !cmd.cleanup)) {
                interrupted = Some(signal);
                child.signal_group(signal);
                terminated_at = Some(Instant::now());
            }
            match terminated_at {
                None if deadline.is_some_and(|d| Instant::now() >= d) => {
                    child.signal_group(if cmd.cleanup {
                        libc::SIGKILL
                    } else {
                        libc::SIGTERM
                    });
                    terminated_at = Some(Instant::now());
                }
                Some(at) if at.elapsed() >= KILL_GRACE => child.signal_group(libc::SIGKILL),
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Whatever the command left behind in its group goes too, before the leader is reaped
        // and the group's ID can go to others.
        if terminated_at.is_some() || interrupted.is_some() {
            child.signal_group(libc::SIGKILL);
        }
        let pid = child.id();
        let status = child.reap()?;
        notify_spawn(Spawn::Finished(pid));
        if let Some(signal) = interrupted {
            return Err(interrupted_err(cmd, signal, Some(log)));
        }
        Ok(Output {
            status: status.code().or_else(|| status.signal().map(|s| 128 + s)),
            stdout: tail(log)?,
            stderr: String::new(),
            timed_out: terminated_at.is_some(),
        })
    }
}

/// `text` with every run ID (a lower-case UUID v7) as "<run>".
fn without_run_ids(text: &str) -> String {
    const SHAPE: &[u8] = b"xxxxxxxx-xxxx-7xxx-xxxx-xxxxxxxxxxxx";
    let is_id = |at: &[u8]| {
        at.len() >= SHAPE.len()
            && at.iter().zip(SHAPE).all(|(c, shape)| match shape {
                b'x' => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
                other => c == other,
            })
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if is_id(rest.as_bytes()) {
            out.push_str("<run>");
            rest = &rest[SHAPE.len()..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// One recorded command and its output, as stored in `tests/fixtures/<tool>/*.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    pub program: String,
    pub args: Vec<String>,
    pub status: Option<i32>,
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// How long a replay of this call takes, for tests of what happens while a command
    /// runs (e.g. a stop signal). Recording does not set it: replays stay instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// A replay of this call panics, for tests of what kr does when a part of it crashes.
    /// Recording does not set it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub panics: bool,
    /// Replayed as often as it is asked for, not once: for what kr looks at again and
    /// again, e.g. the load. Recording does not set it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeats: bool,
    /// A replay of this call goes on until this file is there, for tests in which something
    /// else must happen first. Recording does not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<PathBuf>,
    /// A replay of this call also runs this shell command, as a real call runs its own, and
    /// waits for it: for tests of what goes on when kr is killed. Recording does not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub really: Option<String>,
    /// Files the command leaves, which a replay writes. Recording does not see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<Written>,
}

/// A file a recorded command leaves in a directory it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    /// The option whose value is the directory, e.g. "--output-path".
    pub into: String,
    pub name: String,
    pub text: String,
}

impl Recording {
    fn matches(&self, cmd: &Command) -> bool {
        // Each run has its own ID, also in paths it hands to commands.
        let same = |(a, b): (&String, &String)| a == b || without_run_ids(a) == without_run_ids(b);
        self.program == cmd.program
            && self.args.len() == cmd.args.len()
            && self.args.iter().zip(&cmd.args).all(same)
    }

    fn write(&self, cmd: &Command) -> Result<()> {
        for file in &self.writes {
            let option = cmd.args.iter().position(|a| *a == file.into);
            let dir = option.and_then(|at| cmd.args.get(at + 1));
            let dir = dir.with_context(|| format!("`{cmd}` has no {}", file.into))?;
            let dir = cmd.cwd.as_deref().unwrap_or(Path::new("")).join(dir);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(&file.name), &file.text)?;
        }
        Ok(())
    }

    fn output(&self) -> Output {
        Output {
            status: self.status,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            timed_out: self.timed_out,
        }
    }
}

/// Replays recorded outputs. A command recorded several times is answered in recorded order.
#[derive(Debug)]
pub struct ReplayRunner {
    pending: Mutex<VecDeque<Recording>>,
    used: Mutex<Vec<Recording>>,
    calls: Mutex<Vec<String>>,
}

impl ReplayRunner {
    pub fn new(recordings: Vec<Recording>) -> Self {
        Self {
            pending: Mutex::new(recordings.into()),
            used: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// The command lines answered so far, in call order.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Loads one recording per JSON file, in the given order.
    pub fn from_files<I, P>(paths: I) -> Result<Self>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let recordings = paths
            .into_iter()
            .map(|p| read_recording(p.as_ref()))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::new(recordings))
    }
}

pub fn read_recording(path: &Path) -> Result<Recording> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read recording {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("{} is not a valid recording", path.display()))
}

impl Runner for ReplayRunner {
    fn start(&self, cmd: &Command, log: &Path) -> Result<Box<dyn Background>> {
        let out = self.run_logged(cmd, log)?;
        Ok(Box::new(ReplayedBackground {
            exited: !out.success() || out.timed_out,
        }))
    }
    fn run(&self, cmd: &Command) -> Result<Output> {
        let mut pending = self.pending.lock().unwrap();
        if let Some(i) = pending.iter().position(|r| r.matches(cmd)) {
            let rec = match pending[i].repeats {
                true => pending[i].clone(),
                false => pending.remove(i).unwrap(),
            };
            drop(pending);
            assert!(!rec.panics, "the replay of `{}` panics", cmd.program);
            rec.write(cmd)?;
            let out = rec.output();
            let duration = rec.duration_ms.map(Duration::from_millis);
            let until = rec.until.clone();
            let really = rec.really.clone();
            self.calls.lock().unwrap().push(cmd.to_string());
            self.used.lock().unwrap().push(rec);
            // Like a real command, a replayed one ends early on a stop signal.
            if let Some(script) = &really {
                let sh = Command::new("sh").args(["-c", script]);
                RealRunner.run_logged(&sh, Path::new("/dev/null"))?;
            }
            let started = Instant::now();
            let duration = duration.unwrap_or_default();
            while started.elapsed() < duration || until.as_ref().is_some_and(|f| !f.exists()) {
                if let Some(signal) = stop_signal().filter(|_| !cmd.cleanup) {
                    return Err(interrupted_err(cmd, signal, None));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return Ok(out);
        }
        let times = self
            .used
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.matches(cmd))
            .count();
        if times > 0 {
            bail!("`{cmd}` was recorded {times} time(s) and all recordings are used up");
        }
        bail!("no recording for `{cmd}`; record it with the `record` example of kr-exec")
    }
}

/// Removes machine-specific and secret values from a recording before it is saved.
#[derive(Debug, Clone)]
pub struct Sanitizer {
    home: String,
    user: String,
    secrets: Vec<String>,
}

impl Sanitizer {
    pub fn new(home: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            user: user.into(),
            secrets: Vec::new(),
        }
    }

    pub fn with_secrets<I, S>(mut self, secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.secrets.extend(
            secrets
                .into_iter()
                .map(Into::into)
                .filter(|s| !s.is_empty()),
        );
        self
    }

    pub fn sanitize(&self, rec: Recording) -> Recording {
        Recording {
            program: self.clean(&rec.program),
            args: rec.args.iter().map(|a| self.clean(a)).collect(),
            status: rec.status,
            stdout: self.clean(&rec.stdout),
            stderr: self.clean(&rec.stderr),
            timed_out: rec.timed_out,
            duration_ms: rec.duration_ms,
            panics: rec.panics,
            repeats: rec.repeats,
            until: rec.until,
            really: rec.really,
            writes: rec.writes,
        }
    }

    fn clean(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            text = text.replace(secret.as_str(), "<redacted>");
        }
        // Paths appear plain and, in JSON from tools like simctl, with escaped slashes.
        if !self.home.is_empty() {
            text = text.replace(self.home.as_str(), "~");
            text = text.replace(&self.home.replace('/', "\\/"), "~");
        }
        if !self.user.is_empty() {
            // Only as a path segment: a short user name may also be part of normal words.
            let user = &self.user;
            let users = Path::new("/").join("Users");
            let prefix = format!("{}/{user}/", users.display());
            let redacted = format!("{}/<user>/", users.display());
            text = text.replace(&prefix, &redacted);
            text = text.replace(&prefix.replace('/', "\\/"), &redacted.replace('/', "\\/"));
        }
        text
    }
}

/// Runs commands with another runner and saves every call as a sanitized recording:
/// `<dir>/001-xcodebuild.json`, `<dir>/002-xcrun.json`, … For capturing fixtures.
pub struct RecordingRunner<R> {
    inner: R,
    dir: PathBuf,
    sanitizer: Sanitizer,
    count: AtomicUsize,
}

impl<R: Runner> RecordingRunner<R> {
    pub fn new(inner: R, dir: impl Into<PathBuf>, sanitizer: Sanitizer) -> Self {
        Self {
            inner,
            dir: dir.into(),
            sanitizer,
            count: AtomicUsize::new(0),
        }
    }

    fn save(&self, cmd: &Command, out: &Output, combined: Option<String>) -> Result<()> {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        let name = Path::new(&cmd.program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cmd");
        let rec = self.sanitizer.sanitize(Recording {
            program: cmd.program.clone(),
            args: cmd.args.clone(),
            status: out.status,
            stdout: combined.unwrap_or_else(|| out.stdout.clone()),
            stderr: out.stderr.clone(),
            timed_out: out.timed_out,
            duration_ms: None,
            panics: false,
            repeats: false,
            until: None,
            really: None,
            writes: Vec::new(),
        });
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{n:03}-{name}.json"));
        std::fs::write(&path, serde_json::to_string_pretty(&rec)? + "\n")?;
        Ok(())
    }
}

impl<R: Runner> Runner for RecordingRunner<R> {
    fn start(&self, cmd: &Command, log: &Path) -> Result<Box<dyn Background>> {
        let process = self.inner.start(cmd, log)?;
        self.save(
            cmd,
            &Output {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            },
            None,
        )?;
        Ok(process)
    }
    fn run(&self, cmd: &Command) -> Result<Output> {
        let out = self.inner.run(cmd)?;
        self.save(cmd, &out, None)?;
        Ok(out)
    }

    fn run_logged(&self, cmd: &Command, log: &Path) -> Result<Output> {
        let out = self.inner.run_logged(cmd, log)?;
        // The whole log, not just the tail, so a replay reproduces it.
        let full = std::fs::read_to_string(log).unwrap_or_default();
        self.save(cmd, &out, Some(full))?;
        Ok(out)
    }
}
