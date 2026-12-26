//! Command execution for every external tool kr calls (ADR 0008).
//!
//! Production code takes a `&dyn Runner`; tests pass a [`ReplayRunner`] loaded with
//! real outputs recorded from xcodebuild, simctl and friends.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kr_process::{Lock, Look, Machine, OneStays, OwnChild, System, grace};
use serde::{Deserialize, Serialize};

/// An external command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Hard limit for [`Runner::run_logged`]: the command is ended after it.
    pub timeout: Option<Duration>,
    /// Cleanup must run even after kr received a stop signal.
    pub cleanup: bool,
    /// What [`Runner::run_logged`] uses: the slots and devices that are not given back before
    /// the command is collected (ADR 0036).
    pub locks: Vec<Lock>,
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
            locks: Vec::new(),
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

    pub fn holding(mut self, locks: &[Lock]) -> Self {
        self.locks.extend_from_slice(locks);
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

/// How long a background service has: it does not need more, and several end one by one.
const SERVICE_GRACE: Duration = Duration::from_secs(5);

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

struct Service(OwnChild);

impl Background for Service {
    fn exited(&mut self) -> Result<bool> {
        Ok(self.0.has_exited()?)
    }

    fn stop(&mut self) -> Result<()> {
        let ended = self.0.end()?;
        if !ended.left.is_empty() {
            bail!("{}", still_there(&ended.left));
        }
        Ok(())
    }
}

fn still_there(left: &[u32]) -> String {
    format!("processes {left:?} are still there after SIGKILL")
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
        let child = spawn_logged(&Machine, cmd, log, SERVICE_GRACE)?;
        Ok(Box::new(Service(child)))
    }

    /// Never signals what it starts: neither here nor in the standard library's `output()`,
    /// whose failures only wait too. It does not see stop signals or `cmd.timeout`.
    fn run(&self, cmd: &Command) -> Result<Output> {
        let mut command = std::process::Command::new(&cmd.program);
        command.args(&cmd.args).envs(cmd.env.iter().cloned());
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "kr never signals this one. Until step 3 of ADR 0036, when it goes through OwnChild too: a group of its own needs a kr that passes stop signals on"
        )]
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
    /// command is collected; after one, logged commands no longer start.
    fn run_logged(&self, cmd: &Command, log: &Path) -> Result<Output> {
        catch_stop_signals()?;
        if let Some(signal) = stop_signal().filter(|_| !cmd.cleanup) {
            return Err(interrupted_err(cmd, signal, None));
        }
        // Cleanup has had all its time when it gets to its timeout.
        let grace = if cmd.cleanup { Duration::ZERO } else { grace() };
        let child = spawn_logged(&Machine, cmd, log, grace)?;
        watch(child, cmd, log)
    }
}

fn spawn_logged(
    system: &'static (dyn System + Sync),
    cmd: &Command,
    log: &Path,
    grace: Duration,
) -> Result<OwnChild> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = File::create(log).with_context(|| format!("failed to create {}", log.display()))?;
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
    OwnChild::spawn(system, &mut command, &cmd.locks, grace)
        .with_context(|| format!("failed to start `{cmd}`"))
}

/// Waits until the command is over: by itself, at its timeout, or after a stop signal.
fn watch(mut child: OwnChild, cmd: &Command, log: &Path) -> Result<Output> {
    let deadline = cmd.timeout.map(|t| Instant::now() + t);
    let mut timed_out = false;
    let mut interrupted = None;
    let ended = loop {
        let exited = match child.look()? {
            Look::Over(ended) => break ended,
            look => look == Look::Exited,
        };
        if let (None, Some(signal)) = (interrupted, stop_signal().filter(|_| !cmd.cleanup)) {
            child.stop(signal)?;
            interrupted = Some(signal);
        }
        if interrupted.is_none() && !timed_out && deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = child.stop(libc::SIGTERM)?;
        }
        if exited && interrupted.is_none() && !timed_out {
            child.leave()?;
            continue;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !ended.left.is_empty() {
        // Not `eprintln!`: it panics when stderr is gone.
        let left = still_there(&ended.left);
        let _ = writeln!(std::io::stderr(), "warning: `{}`: {left}", cmd.program);
    }
    if let Some(signal) = interrupted {
        return Err(interrupted_err(cmd, signal, Some(log)));
    }
    let code = |status: std::process::ExitStatus| {
        let signal = || status.signal().map(|s| 128 + s);
        status.code().or_else(signal)
    };
    Ok(Output {
        status: ended.status.and_then(code),
        stdout: tail(log)?,
        stderr: String::new(),
        timed_out,
    })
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
    /// Files the command leaves, which a replay writes. Recording does not see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<Written>,
    /// A shell command that a replay of this call really runs, with the locks of the call, for
    /// tests of what kr does about processes. With `until`, only until that file is there: then
    /// the replay panics (`panics`) or ends the command. The output is the recorded one.
    /// Recording does not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub really: Option<String>,
    /// One more process seems to belong to what `really` runs, and to outlive SIGKILL.
    /// Recording does not set it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stays: bool,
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

    /// Runs `really`, up to where the replay goes on without it.
    fn run_really(&self, script: &str, cmd: &Command) -> Result<()> {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]);
        let (system, grace): (&'static (dyn System + Sync), _) = match self.stays {
            true => (&OneStays, Duration::from_millis(200)),
            false => (&Machine, grace()),
        };
        let mut child = OwnChild::spawn(system, &mut command, &cmd.locks, grace)?;
        while self.until.as_ref().is_none_or(|f| !f.exists()) {
            let look = child.look()?;
            if let Look::Over(_) = look {
                return Ok(());
            }
            match stop_signal() {
                Some(signal) => drop(child.stop(signal)?),
                None if look == Look::Exited => child.leave()?,
                None => {}
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!self.panics, "the replay of `{}` panics", cmd.program);
        child.end()?;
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
            if let Some(script) = &rec.really {
                rec.run_really(script, cmd)?;
            }
            assert!(!rec.panics, "the replay of `{}` panics", cmd.program);
            rec.write(cmd)?;
            let out = rec.output();
            let duration = rec.duration_ms.map(Duration::from_millis);
            let until = rec.until.clone();
            self.calls.lock().unwrap().push(cmd.to_string());
            self.used.lock().unwrap().push(rec);
            // Like a real command, a replayed one ends early on a stop signal.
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
            writes: rec.writes,
            really: rec.really,
            stays: rec.stays,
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
            writes: Vec::new(),
            really: None,
            stays: false,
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
