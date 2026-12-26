//! `kr check`: the pre-check before the simulator queue (spec §5, ADR 0005). Holds
//! only a `build` slot: generate the project, compile with the app's own settings,
//! confirm every test filter names real tests, check data isolation.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::Args;
use kr_config::{Destination, Platform, ProjectConfig, Suite};
use kr_events::{Event, EventKind, RunId};
use kr_exec::{Command, Runner};
use kr_resource::{Resource, Slot};
use kr_xcode::{TestSymbols, XcTestRun, Xcodebuild, error_summary};
use serde::Serialize;
use serde_json::json;

use super::human_duration;
use super::run::named::Named;
use crate::slots::End;
use crate::{Ctx, Loaded, compilation_cache, slots};

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Scenarios or suites to check. Default: the `default` gate, else everything.
    targets: Vec<String>,

    /// Check the scenarios and suites of this gate.
    #[arg(long, conflicts_with = "targets")]
    gate: Option<String>,

    /// Check for a run on this real device (name, UDID or CoreDevice identifier): its
    /// prerequisites first, then build for iOS devices and read the signing back.
    #[arg(long, value_name = "NAME")]
    device: Option<String>,
}

/// Where kr builds, relative to the directory xcodebuild runs in.
pub const DERIVED_DATA: &str = "build/kr/DerivedData";
const GENERATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const BUILD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// What to check.
#[derive(Clone, Default)]
pub struct Selection {
    pub scenarios: Vec<String>,
    pub suites: Vec<String>,
    /// Scenarios and simulator suites run on a real device: build them for iOS devices.
    pub on_device: bool,
    /// The UDID of that device once it is found: builds go to it, so automatic signing
    /// makes a profile that includes it.
    pub device: Option<String>,
    pub selection: Option<crate::selection::SelectionReport>,
    /// Tests named one by one, instead of scenarios and suites.
    pub(crate) named: Option<Named>,
}

impl Selection {
    /// Suites, then scenarios; or the filters of named tests.
    pub fn names(&self) -> Vec<String> {
        let named = self.named.iter().flat_map(|n| &n.only);
        let names = self.suites.iter().chain(&self.scenarios).chain(named);
        names.cloned().collect()
    }
}

pub fn select(
    project: &ProjectConfig,
    targets: &[String],
    gate: Option<&str>,
) -> Result<Selection> {
    if !targets.is_empty() {
        let mut sel = Selection {
            ..Selection::default()
        };
        for t in targets {
            if project.scenarios.contains_key(t) {
                sel.scenarios.push(t.clone());
            } else if project.suites.contains_key(t) {
                sel.suites.push(t.clone());
            } else {
                let known: Vec<&str> = project
                    .scenarios
                    .keys()
                    .chain(project.suites.keys())
                    .map(String::as_str)
                    .collect();
                bail!(
                    "`{t}` is neither a scenario nor a suite in .kr.toml; known: {}",
                    known.join(", ")
                );
            }
        }
        return Ok(sel);
    }
    let gate_name = gate.unwrap_or("default");
    match project.gates.get(gate_name) {
        Some(g) => Ok(Selection {
            scenarios: project.gate_scenarios(g),
            suites: g.suites.clone(),
            ..Selection::default()
        }),
        None if gate.is_some() => {
            let known: Vec<&str> = project.gates.keys().map(String::as_str).collect();
            bail!(
                "no gate `{gate_name}` in .kr.toml; known: {}",
                known.join(", ")
            )
        }
        None => Ok(Selection {
            scenarios: project.scenarios.keys().cloned().collect(),
            suites: project.suites.keys().cloned().collect(),
            ..Selection::default()
        }),
    }
}

/// One xcodebuild invocation, shared by every scenario or suite that needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildJob {
    /// Working directory relative to the repo root; empty for the root.
    pub dir: PathBuf,
    pub action: &'static str,
    pub scheme: String,
    pub destination: String,
    /// Filters to confirm against the built tests, with where they are written.
    pub filters: Vec<Filter>,
    /// Holds the app the scenarios drive (isolation is checked on it).
    pub scenarios: bool,
    /// Not kr's to build: the `.xctestrun` that says what to run (`kr run --xctestrun`).
    pub given: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub test: String,
    /// Key path in .kr.toml, e.g. ["scenarios", "ratings", "only"], and the index. Empty
    /// for a filter from the command line.
    pub path: Vec<String>,
    pub index: usize,
}

/// Where builds for real iOS devices go before the device is known.
pub const DEVICE_DESTINATION: &str = "generic/platform=iOS";

/// Where builds for the selected real device go.
fn device_destination(sel: &Selection) -> String {
    sel.device.as_deref().map_or_else(
        || DEVICE_DESTINATION.to_owned(),
        |udid| format!("platform=iOS,id={udid}"),
    )
}

/// "iOS 18.6" → the generic simulator destination of its platform.
pub fn simulator_destination(runtime: &str) -> String {
    let platform = runtime.split_whitespace().next().unwrap_or("iOS");
    format!("generic/platform={platform} Simulator")
}

fn runtime_of<'a>(project: &'a ProjectConfig, kind: Option<&str>) -> Option<&'a str> {
    let kind = project
        .simulators
        .devices
        .get(kind.unwrap_or(kr_config::DEFAULT_DEVICE))?;
    kind.runtime
        .as_deref()
        .or(project.simulators.runtime.as_deref())
}

fn filters(kind: &str, name: &str, only: &[String], skip: &[String]) -> Vec<Filter> {
    let mut out: Vec<Filter> = only
        .iter()
        .enumerate()
        .map(|(i, t)| Filter {
            test: t.clone(),
            path: vec![kind.to_owned(), name.to_owned(), "only".to_owned()],
            index: i,
        })
        .collect();
    out.extend(skip.iter().enumerate().map(|(i, t)| Filter {
        test: t.clone(),
        path: vec![kind.to_owned(), name.to_owned(), "skip".to_owned()],
        index: i,
    }));
    out
}

/// The builds needed for `sel`, merged when they are the same invocation.
pub fn build_jobs(project: &ProjectConfig, sel: &Selection) -> Result<Vec<BuildJob>> {
    let mut jobs: Vec<BuildJob> = Vec::new();
    let add = |job: BuildJob, jobs: &mut Vec<BuildJob>| match jobs.iter_mut().find(|j| {
        j.dir == job.dir
            && j.action == job.action
            && j.scheme == job.scheme
            && j.destination == job.destination
    }) {
        Some(existing) => {
            existing.filters.extend(job.filters);
            existing.scenarios |= job.scenarios;
        }
        None => jobs.push(job),
    };
    if let Some(named) = &sel.named {
        let scheme = match (&named.xctestrun, &project.project.scheme) {
            (Some(_), _) => String::new(),
            (None, Some(scheme)) => scheme.clone(),
            (None, None) => bail!("--only needs [project].scheme in .kr.toml"),
        };
        let runtime = runtime_of(project, Some(&named.kind)).unwrap_or("iOS");
        let filter = |(index, test): (usize, &String)| Filter {
            test: test.clone(),
            path: Vec::new(),
            index,
        };
        add(
            BuildJob {
                dir: PathBuf::new(),
                action: "build-for-testing",
                scheme,
                given: named.xctestrun.clone(),
                destination: if sel.on_device {
                    device_destination(sel)
                } else {
                    simulator_destination(runtime)
                },
                filters: named.only.iter().enumerate().map(filter).collect(),
                scenarios: true,
            },
            &mut jobs,
        );
    }
    for name in &sel.scenarios {
        let scenario = &project.scenarios[name];
        let Some(scheme) = &project.project.scheme else {
            bail!("scenarios need [project].scheme in .kr.toml");
        };
        let runtime = runtime_of(project, scenario.device.as_deref()).unwrap_or("iOS");
        let destination = if sel.on_device {
            device_destination(sel)
        } else {
            simulator_destination(runtime)
        };
        add(
            BuildJob {
                dir: PathBuf::new(),
                action: "build-for-testing",
                scheme: scheme.clone(),
                given: None,
                destination,
                filters: filters("scenarios", name, &scenario.only, &scenario.skip),
                scenarios: true,
            },
            &mut jobs,
        );
    }
    for name in &sel.suites {
        match &project.suites[name] {
            Suite::Build {
                dir,
                scheme,
                platforms,
                ..
            } => {
                let platforms = if platforms.is_empty() {
                    &project.project.platforms
                } else {
                    platforms
                };
                for p in platforms {
                    add(
                        BuildJob {
                            dir: dir.clone().unwrap_or_default(),
                            action: "build",
                            scheme: scheme.clone(),
                            given: None,
                            destination: format!("generic/platform={}", p.as_str()),
                            filters: Vec::new(),
                            scenarios: false,
                        },
                        &mut jobs,
                    );
                }
            }
            Suite::Test {
                dir,
                scheme,
                only,
                skip,
                destination,
                device,
                ..
            } => {
                let destination = match destination {
                    Destination::Simulator if sel.on_device => device_destination(sel),
                    Destination::Simulator => simulator_destination(
                        runtime_of(project, device.as_deref()).unwrap_or("iOS"),
                    ),
                    Destination::Macos => format!("generic/platform={}", Platform::Macos.as_str()),
                };
                add(
                    BuildJob {
                        dir: dir.clone().unwrap_or_default(),
                        action: "build-for-testing",
                        scheme: scheme.clone(),
                        given: None,
                        destination,
                        filters: filters("suites", name, only, skip),
                        scenarios: false,
                    },
                    &mut jobs,
                );
            }
            Suite::Command { .. } => {}
        }
    }
    Ok(jobs)
}

impl BuildJob {
    /// The xcodebuild command; the project file, configuration and build settings of
    /// [project] apply only to jobs at the repo root.
    pub fn command(&self, project: &ProjectConfig, root: &Path) -> Command {
        let info = &project.project;
        let at_root = self.dir.as_os_str().is_empty();
        let mut xb = Xcodebuild::new(self.action)
            .scheme(&self.scheme)
            .destination(&self.destination)
            .derived_data(DERIVED_DATA);
        if at_root {
            xb = xb
                .project(info.xcodeproj.clone(), info.workspace.clone())
                .configuration(info.configuration.as_deref())
                .settings(info.build_settings.clone());
        }
        if self.for_device() {
            // Automatic signing may need a profile that includes the device.
            xb = xb.args(["-allowProvisioningUpdates"]);
            if project.signing.register_devices {
                xb = xb.args(["-allowProvisioningDeviceRegistration"]);
            }
        }
        xb.command().current_dir(root.join(&self.dir))
    }

    /// Test products for real iOS devices, signed with a developer certificate.
    pub fn for_device(&self) -> bool {
        self.action == "build-for-testing"
            && (self.destination == DEVICE_DESTINATION
                || self.destination.starts_with("platform=iOS,id="))
    }

    /// The `.xctestrun` this job wrote.
    pub fn xctestrun(&self, root: &Path) -> Result<PathBuf> {
        if let Some(file) = &self.given {
            return Ok(file.clone());
        }
        XcTestRun::find_for(&self.products(root), &self.scheme, self.for_device())
    }

    /// Records the input hash of the last successful build of this job.
    pub fn marker(&self, root: &Path) -> PathBuf {
        let key = blake3::hash(self.label().as_bytes()).to_hex();
        root.join(&self.dir)
            .join("build/kr")
            .join(format!("built-{}.json", &key[..16]))
    }

    pub fn products(&self, root: &Path) -> PathBuf {
        if let Some(dir) = self.given.as_deref().and_then(Path::parent) {
            return dir.to_owned();
        }
        root.join(&self.dir)
            .join(DERIVED_DATA)
            .join("Build/Products")
    }

    pub fn label(&self) -> String {
        let dir = if self.dir.as_os_str().is_empty() {
            String::new()
        } else {
            format!("{}: ", self.dir.display())
        };
        format!(
            "{dir}{} {} ({})",
            self.action, self.scheme, self.destination
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StepResult {
    pub step: String,
    pub ok: bool,
    pub duration_ms: u64,
    /// At most three lines on failure.
    pub summary: Vec<String>,
    pub log: Option<PathBuf>,
    /// Something to know whether the step passed or not, e.g. that it passed only
    /// with a clean compilation cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Records each step as an event and keeps the results for the report.
pub struct Steps<'a> {
    pub loaded: &'a Loaded,
    pub run_id: RunId,
    pub command: &'static str,
    pub results: Vec<StepResult>,
    /// Builds skipped because their inputs did not change.
    pub cached: Vec<String>,
}

impl Steps<'_> {
    pub fn finish(
        &mut self,
        step: &str,
        started: Instant,
        ok: bool,
        summary: Vec<String>,
        log: Option<PathBuf>,
    ) -> Result<bool> {
        self.finish_with(step, started, ok, summary, log, json!({}))
    }

    /// Like [`Steps::finish`], with more fields for the event.
    pub fn finish_with(
        &mut self,
        step: &str,
        started: Instant,
        ok: bool,
        summary: Vec<String>,
        log: Option<PathBuf>,
        extra: serde_json::Value,
    ) -> Result<bool> {
        let duration_ms = started.elapsed().as_millis() as u64;
        let mut fields =
            json!({ "command": self.command, "step": step, "ok": ok, "duration_ms": duration_ms });
        if let (Some(fields), Some(extra)) = (fields.as_object_mut(), extra.as_object()) {
            fields.extend(extra.clone());
        }
        self.loaded.events().append(&Event::now(
            self.run_id,
            self.loaded.project(),
            EventKind::StepEnd,
            fields,
        ))?;
        self.results.push(StepResult {
            step: step.to_owned(),
            ok,
            duration_ms,
            summary,
            log,
            note: None,
        });
        Ok(ok)
    }

    /// Runs a long command into `<run dir>/<step>.log` and records the step.
    pub fn run_logged(&mut self, runner: &dyn Runner, step: &str, cmd: &Command) -> Result<bool> {
        self.run_logged_with(runner, step, cmd, |_| json!({}))
    }

    /// Like [`Steps::run_logged`]; `extra` reads the finished log for more event fields.
    pub fn run_logged_with(
        &mut self,
        runner: &dyn Runner,
        step: &str,
        cmd: &Command,
        extra: impl FnOnce(&Path) -> serde_json::Value,
    ) -> Result<bool> {
        let started = Instant::now();
        let log = self
            .loaded
            .run_dir(self.run_id)
            .join(format!("{}.log", file_name(step)));
        let out = runner.run_logged(cmd, &log)?;
        let ok = out.success();
        let summary = if ok {
            Vec::new()
        } else if out.timed_out {
            vec![format!(
                "timed out after {}",
                human_duration(cmd.timeout.unwrap_or_default())
            )]
        } else {
            error_summary(&format!("{}{}", out.stdout, out.stderr))
        };
        let extra = extra(&log);
        self.finish_with(step, started, ok, summary, Some(log), extra)
    }
}

fn file_name(step: &str) -> String {
    step.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn run(ctx: &Ctx, args: CheckArgs) -> Result<ExitCode> {
    let loaded = ctx.load()?;
    let (project, root) = loaded.require_project()?;
    let mut sel = select(project, &args.targets, args.gate.as_deref())?;
    sel.on_device = args.device.is_some();
    super::remote::check_signing_in_ssh_session(ctx, project, &sel)?;
    let runner = ctx.runner()?;
    if let Some(name) = &args.device {
        let inspected = super::device::inspect(ctx, &loaded, runner.as_ref(), name)?;
        inspected.require()?;
        sel.device = inspected.device.udid;
    }
    let jobs = build_jobs(project, &sel)?;
    let run_id = RunId::new();
    let developer_dir = loaded.developer_dir(ctx)?;
    let task = format!("check {}", describe(&sel));
    let taken = slots::take(
        ctx,
        &loaded,
        runner.as_ref(),
        run_id,
        Resource::Build,
        &task,
    )?;
    let mut steps = Steps {
        loaded: &loaded,
        run_id,
        command: "check",
        results: Vec::new(),
        cached: Vec::new(),
    };
    let result = check(
        project,
        &root,
        &jobs,
        runner.as_ref(),
        developer_dir.as_deref(),
        &loaded,
        &taken.slot,
        &mut steps,
    );
    let ok = matches!(result, Ok(true));
    slots::give_back(ctx, &loaded, run_id, taken, None, End::ok(ok))?;
    result?;
    report(ctx, &steps.results, ok)?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn describe(sel: &Selection) -> String {
    let mut names: Vec<&str> = sel
        .scenarios
        .iter()
        .chain(&sel.suites)
        .map(String::as_str)
        .collect();
    if names.len() > 3 {
        let more = names.len() - 3;
        names.truncate(3);
        return format!("{} +{more}", names.join(","));
    }
    names.join(",")
}

pub fn with_xcode(cmd: Command, developer_dir: Option<&Path>) -> Command {
    match developer_dir {
        Some(dir) => cmd.env("DEVELOPER_DIR", dir.display().to_string()),
        None => cmd,
    }
}

/// The check steps; returns whether all passed. Stops at the first failing step.
/// Builds whose inputs are unchanged since their last successful build are skipped.
/// `slot` is the `build` slot they run under.
#[allow(clippy::too_many_arguments)]
pub fn check(
    project: &ProjectConfig,
    root: &Path,
    jobs: &[BuildJob],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    loaded: &Loaded,
    slot: &Slot,
    steps: &mut Steps<'_>,
) -> Result<bool> {
    let hashes = job_hashes(project, root, jobs, runner, developer_dir);
    let todo = stale(jobs, &hashes, root, steps);
    if !build(project, root, &todo, runner, developer_dir, slot, steps)? {
        return Ok(false);
    }
    verify(project, root, jobs, runner, developer_dir, loaded, steps)
}

/// Generates the project (if anything needs building) and runs the builds, recording
/// each successful build's input hash next to its products. `slot` is the `build` slot they
/// run under.
pub fn build(
    project: &ProjectConfig,
    root: &Path,
    todo: &[(&BuildJob, Option<String>)],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    slot: &Slot,
    steps: &mut Steps<'_>,
) -> Result<bool> {
    if todo.is_empty() {
        return Ok(true);
    }
    let locks = std::slice::from_ref(slot.lock());
    if let Some(generate) = &project.project.generate {
        let cmd = Command::new("sh")
            .args(["-c", generate.as_str()])
            .current_dir(root)
            .timeout(GENERATE_TIMEOUT)
            .holding(locks);
        if !steps.run_logged(runner, "generate", &cmd)? {
            return Ok(false);
        }
    }
    let cache = compilation_cache::dir(project, steps.loaded);
    for (job, hash) in todo {
        let cmd = with_xcode(job.command(project, root), developer_dir)
            .timeout(BUILD_TIMEOUT)
            .holding(locks);
        let step = format!("build {}", job.label());
        let built = match &cache {
            Some(dir) => {
                let clean = root.join("build/kr/CleanCompilationCache");
                compilation_cache::build(runner, steps, &step, &cmd, root, dir, &clean)?
            }
            None => steps.run_logged_with(runner, &step, &cmd, |_| compilation_cache::off())?,
        };
        if !built {
            return Ok(false);
        }
        if let Some(hash) = hash {
            let marker = job.marker(root);
            if let Some(dir) = marker.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(
                &marker,
                json!({ "hash": hash, "job": job.label() }).to_string(),
            )?;
        }
    }
    Ok(true)
}

/// Static checks of built products: test filters and data isolation.
pub fn verify(
    project: &ProjectConfig,
    root: &Path,
    jobs: &[BuildJob],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    loaded: &Loaded,
    steps: &mut Steps<'_>,
) -> Result<bool> {
    let project_file = loaded.project_file.as_deref();
    let started = Instant::now();
    let mut problems = Vec::new();
    for job in jobs.iter().filter(|j| !j.filters.is_empty()) {
        problems.extend(check_filters(
            job,
            root,
            runner,
            developer_dir,
            project_file,
        )?);
    }
    if !steps.finish(
        "filters",
        started,
        problems.is_empty(),
        first_three(&problems),
        None,
    )? {
        return Ok(false);
    }
    let iso = &project.isolation;
    if !(iso.bundle_ids.is_empty() && iso.entitlements.is_empty()) {
        let started = Instant::now();
        let mut problems = Vec::new();
        for job in jobs.iter().filter(|j| j.scenarios) {
            problems.extend(check_isolation(
                project,
                job,
                root,
                runner,
                developer_dir,
                project_file,
            )?);
        }
        if !steps.finish(
            "isolation",
            started,
            problems.is_empty(),
            first_three(&problems),
            None,
        )? {
            return Ok(false);
        }
    }
    if !jobs.iter().any(BuildJob::for_device) {
        return Ok(true);
    }
    // Before anything is installed on a device: what the build is signed with.
    let started = Instant::now();
    let mut problems = Vec::new();
    for job in jobs.iter().filter(|j| j.for_device()) {
        problems.extend(check_signing(
            project,
            job,
            root,
            runner,
            developer_dir,
            project_file,
        )?);
    }
    steps.finish(
        "signing",
        started,
        problems.is_empty(),
        first_three(&problems),
        None,
    )
}

const ICLOUD_ENVIRONMENT: &str = "com.apple.developer.icloud-container-environment";

/// Reads back what a device build's apps are signed with (pitfalls P4): the team
/// ([signing].team), the entitlements ([isolation].entitlements) and, for an app with
/// iCloud entitlements, the iCloud container environment (Development unless
/// [isolation].entitlements allows otherwise).
fn check_signing(
    project: &ProjectConfig,
    job: &BuildJob,
    root: &Path,
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    project_file: Option<&Path>,
) -> Result<Vec<String>> {
    let products = job.products(root);
    let run = XcTestRun::read(&job.xctestrun(root)?)?;
    let mut apps: Vec<&Path> = run
        .targets
        .iter()
        .filter_map(|t| t.app.as_deref())
        .collect();
    apps.sort();
    apps.dedup();
    let expected = project.signing.team.as_deref();
    let at_team = at(project_file, &["signing".into(), "team".into()], None);
    let mut problems = Vec::new();
    for app in apps {
        let name = app.display();
        let run_codesign =
            |cmd: Command| runner.run(&with_xcode(cmd, developer_dir).current_dir(&products));
        let details = run_codesign(kr_xcode::signature_command(app))?;
        let team = kr_xcode::team_identifier(&format!("{}{}", details.stdout, details.stderr));
        match (team.as_deref(), expected) {
            (None, _) => problems.push(format!(
                "{name} is not signed by a team (ad hoc or unsigned), so a device will not install it; set DEVELOPMENT_TEAM{} and automatic signing for the app, then run again",
                expected.map(|t| format!(" = {t}")).unwrap_or_default()
            )),
            (Some(team), None) => problems.push(format!(
                "{name} is signed by team {team}, but .kr.toml does not say which team to expect; if {team} is right, add [signing] team = \"{team}\"{}",
                project_file.map(|f| format!(" to {}", f.display())).unwrap_or_default()
            )),
            (Some(team), Some(want)) if team != want => problems.push(format!(
                "{name} is signed by team {team}, not {want}{at_team}; set DEVELOPMENT_TEAM = {want} for the app (or in [project].build_settings), then run again"
            )),
            _ => {}
        }
        let out = run_codesign(kr_xcode::signed_entitlements_command(app))?;
        if !out.success() {
            problems.push(format!(
                "cannot read the entitlements {name} is signed with: {}",
                out.stderr.trim()
            ));
            continue;
        }
        let entitlements = kr_xcode::parse_signed_entitlements(&out.stdout)?;
        for (key, allowed) in project
            .isolation
            .entitlements
            .iter()
            .filter(|(k, _)| *k != ICLOUD_ENVIRONMENT)
        {
            let Some(value) = entitlements.get(key) else {
                continue;
            };
            for v in plist_strings(value).iter().filter(|v| !allowed.contains(v)) {
                problems.push(format!(
                    "{name} is signed with entitlement {key} = `{v}`, allowed: {allowed:?}{}",
                    at(
                        project_file,
                        &["isolation".into(), "entitlements".into(), key.clone()],
                        None
                    )
                ));
            }
        }
        let uses_icloud = entitlements
            .keys()
            .any(|k| k.starts_with("com.apple.developer.icloud-") && k != ICLOUD_ENVIRONMENT);
        if !uses_icloud {
            continue;
        }
        let allowed = project
            .isolation
            .entitlements
            .get(ICLOUD_ENVIRONMENT)
            .cloned()
            .unwrap_or_else(|| vec!["Development".to_owned()]);
        let at_env = at(
            project_file,
            &[
                "isolation".into(),
                "entitlements".into(),
                ICLOUD_ENVIRONMENT.into(),
            ],
            None,
        );
        match entitlements.get(ICLOUD_ENVIRONMENT).and_then(|v| v.as_string()) {
            None => problems.push(format!(
                "{name} has iCloud entitlements but is signed without {ICLOUD_ENVIRONMENT}, so kr cannot tell which iCloud environment it uses; add it with `Development` to the app's entitlements file, then run again"
            )),
            Some(env) if !allowed.iter().any(|a| a == env) => problems.push(format!(
                "{name} is signed for the iCloud {env} environment; tests may only use {allowed:?}{at_env}; set {ICLOUD_ENVIRONMENT} to `Development` in the app's entitlements file, then run again"
            )),
            Some(_) => {}
        }
    }
    Ok(problems)
}

fn plist_strings(value: &plist::Value) -> Vec<String> {
    match value {
        plist::Value::String(s) => vec![s.clone()],
        plist::Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_string().map(str::to_owned))
            .collect(),
        other => vec![format!("{other:?}")],
    }
}

/// Input hashes of the jobs: files git knows about in the job's directory (tracked and
/// untracked, not ignored) by content, plus the command line, the Xcode and the
/// generate command. `None` when git cannot list the files: always build then.
pub fn job_hashes(
    project: &ProjectConfig,
    root: &Path,
    jobs: &[BuildJob],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
) -> Vec<Option<String>> {
    calculate_job_inputs(project, root, jobs, runner, developer_dir, false)
        .into_iter()
        .map(|job| job.map(|j| j.hash))
        .collect()
}

#[derive(Debug, Serialize)]
pub struct JobHash {
    pub job: String,
    pub hash: String,
    pub inputs: HashInputs,
}

#[derive(Debug, Serialize)]
pub struct HashInputs {
    pub files: Vec<FileInput>,
    pub command: Vec<String>,
    pub developer_dir: String,
    pub generate: String,
}

#[derive(Debug, Serialize)]
pub struct FileInput {
    pub path: String,
    pub content_hash: Option<String>,
    pub bytes: Option<usize>,
    pub missing: bool,
}

/// The same inputs as the cache, exposed by `kr hash`. A missing file has the
/// `<missing>` marker in `input_hash`, and is explicit in this diagnostic view.
pub fn job_inputs(
    project: &ProjectConfig,
    root: &Path,
    jobs: &[BuildJob],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
) -> Vec<Option<JobHash>> {
    calculate_job_inputs(project, root, jobs, runner, developer_dir, true)
}

fn calculate_job_inputs(
    project: &ProjectConfig,
    root: &Path,
    jobs: &[BuildJob],
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    explain: bool,
) -> Vec<Option<JobHash>> {
    let list = Command::new("git")
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .current_dir(root);
    let files: Option<Vec<String>> = runner.run(&list).ok().filter(|o| o.success()).map(|o| {
        o.stdout
            .split('\0')
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect()
    });
    jobs.iter()
        .map(|job| {
            if job.given.is_some() {
                return None; // kr does not know what it was built from
            }
            let files = files.as_ref()?;
            let cmd = job.command(project, root);
            let xcode = developer_dir
                .map(|d| d.display().to_string())
                .unwrap_or_default();
            let generate = project.project.generate.clone().unwrap_or_default();
            let mut command = vec![cmd.program];
            command.extend(cmd.args);
            let mut parts: Vec<&str> = command.iter().map(String::as_str).collect();
            parts.extend([xcode.as_str(), generate.as_str()]);
            let hash = kr_run::input_hash(root, files, &parts).ok()?;
            let mut files: Vec<_> = files
                .iter()
                .filter(|_| explain)
                .map(|file| {
                    let bytes = std::fs::read(root.join(file)).ok();
                    FileInput {
                        path: file.clone(),
                        content_hash: bytes.as_ref().map(|b| blake3::hash(b).to_hex().to_string()),
                        bytes: bytes.as_ref().map(Vec::len),
                        missing: bytes.is_none(),
                    }
                })
                .collect();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            Some(JobHash {
                job: job.label(),
                hash,
                inputs: HashInputs {
                    files,
                    command,
                    developer_dir: xcode,
                    generate,
                },
            })
        })
        .collect()
}

/// True if the job's last successful build had these inputs (and, for
/// build-for-testing, its products are still there).
pub fn is_fresh(job: &BuildJob, root: &Path, hash: Option<&str>) -> bool {
    why_stale(job, root, hash).is_none()
}

/// Why the job needs building, or `None` if it is fresh.
pub fn why_stale(job: &BuildJob, root: &Path, hash: Option<&str>) -> Option<&'static str> {
    let Some(hash) = hash else {
        return Some("git cannot list the files; kr always builds then");
    };
    let Some(stored) = std::fs::read_to_string(job.marker(root))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["hash"].as_str().map(str::to_owned))
    else {
        return Some("never built with kr here");
    };
    if stored != hash {
        return Some("inputs changed since the last build");
    }
    if job.action != "build" && job.xctestrun(root).is_err() {
        return Some("test products are missing");
    }
    None
}

/// The jobs that need building; records a cache hit (once) for the others.
pub fn stale<'j>(
    jobs: &'j [BuildJob],
    hashes: &[Option<String>],
    root: &Path,
    steps: &mut Steps<'_>,
) -> Vec<(&'j BuildJob, Option<String>)> {
    let mut todo = Vec::new();
    for (job, hash) in jobs.iter().zip(hashes) {
        if job.given.is_some() {
            continue; // not kr's to build
        }
        if !is_fresh(job, root, hash.as_deref()) {
            todo.push((job, hash.clone()));
            continue;
        }
        if !steps.cached.contains(&job.label()) {
            steps.cached.push(job.label());
            let _ = steps.loaded.events().append(&Event::now(
                steps.run_id,
                steps.loaded.project(),
                EventKind::BuildCacheHit,
                json!({ "job": job.label(), "hash": hash }),
            ));
        }
    }
    todo
}

fn first_three(problems: &[String]) -> Vec<String> {
    problems.iter().take(3).cloned().collect()
}

fn at(project_file: Option<&Path>, path: &[String], index: Option<usize>) -> String {
    if path.is_empty() {
        return " (from --only)".to_owned();
    }
    let Some(file) = project_file else {
        return String::new();
    };
    let segs: Vec<&str> = path.iter().map(String::as_str).collect();
    match kr_config::locate(file, &segs, index) {
        Some((line, col)) => format!(" ({}:{line}:{col})", file.display()),
        None => format!(" ({})", file.display()),
    }
}

fn check_filters(
    job: &BuildJob,
    root: &Path,
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    project_file: Option<&Path>,
) -> Result<Vec<String>> {
    let products = job.products(root);
    let run = XcTestRun::read(&job.xctestrun(root)?)?;
    let mut symbols = TestSymbols::default();
    let mut problems = Vec::new();
    let wanted: std::collections::BTreeSet<&str> = job
        .filters
        .iter()
        .map(|f| f.test.split('/').next().unwrap_or(""))
        .collect();
    for target in run
        .targets
        .iter()
        .filter(|t| wanted.contains(t.name.as_str()))
    {
        let binary = target
            .bundle
            .join(target.bundle.file_stem().unwrap_or_default());
        let cmd = with_xcode(TestSymbols::command(&binary), developer_dir).current_dir(&products);
        let out = runner.run(&cmd)?;
        // Without symbols the device still finds out which named tests there are.
        let named = |f: &Filter| f.path.is_empty();
        if !out.success() && job.filters.iter().all(named) {
            continue;
        }
        if !out.success() {
            problems.push(format!(
                "cannot read the symbols of {}: {}",
                target.bundle.display(),
                out.stderr.trim()
            ));
            continue;
        }
        symbols.add(&target.module, &out.stdout);
    }
    for f in &job.filters {
        let target = f.test.split('/').next().unwrap_or("");
        let module = run
            .target(target)
            .map_or(target.to_owned(), |t| t.module.clone());
        let as_module = f.test.replacen(target, &module, 1);
        let where_ = at(project_file, &f.path, Some(f.index));
        if run.target(target).is_none() {
            let known: Vec<&str> = run.targets.iter().map(|t| t.name.as_str()).collect();
            let builds = match &job.given {
                Some(file) => format!("{} does not have", file.display()),
                None => format!("scheme {} does not build", job.scheme),
            };
            problems.push(format!(
                "`{}` names test target `{target}`, which {builds} (it has {}){where_}",
                f.test,
                known.join(", ")
            ));
        } else if f.path.is_empty() {
            // A device decides what a name on the command line selects; stop only one that
            // certainly selects nothing (ADR 0035).
            if !symbols.may_match(&as_module) {
                let known = "no class, suite or function of that name is in the test bundle";
                problems.push(format!("`{}` matches no test: {known}{where_}", f.test));
            }
        } else if !symbols.matches(&as_module) {
            problems.push(format!("`{}` matches no test{where_}", f.test));
        }
    }
    Ok(problems)
}

fn check_isolation(
    project: &ProjectConfig,
    job: &BuildJob,
    root: &Path,
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
    project_file: Option<&Path>,
) -> Result<Vec<String>> {
    let iso = &project.isolation;
    let products = job.products(root);
    let run = XcTestRun::read(&job.xctestrun(root)?)?;
    let mut apps: Vec<&Path> = run
        .targets
        .iter()
        .filter_map(|t| t.app.as_deref())
        .collect();
    apps.sort();
    apps.dedup();
    let mut problems = Vec::new();
    for app in apps {
        let bundle_id = kr_xcode::bundle_identifier(&products.join(app))?;
        if !iso.bundle_ids.is_empty() && !iso.bundle_ids.contains(&bundle_id) {
            problems.push(format!(
                "{} has bundle id `{bundle_id}`, not one of the synthetic ids {:?}; tests could touch real user data{}",
                app.display(),
                iso.bundle_ids,
                at(project_file, &["isolation".into(), "bundle_ids".into()], None)
            ));
        }
        // A device build's entitlements are in its signature: the signing step reads them.
        if iso.entitlements.is_empty() || job.for_device() {
            continue;
        }
        let exe = kr_xcode::executable(&products.join(app))?;
        let exe = exe.strip_prefix(&products).unwrap_or(&exe).to_owned();
        let out = runner.run(
            &with_xcode(kr_xcode::entitlements_command(&exe), developer_dir).current_dir(&products),
        )?;
        let entitlements = kr_xcode::parse_entitlements_dump(&out.stdout)?;
        for (key, allowed) in &iso.entitlements {
            let Some(value) = entitlements.get(key) else {
                continue;
            };
            let values: Vec<String> = match value {
                plist::Value::String(s) => vec![s.clone()],
                plist::Value::Array(a) => a
                    .iter()
                    .filter_map(|v| v.as_string().map(str::to_owned))
                    .collect(),
                other => vec![format!("{other:?}")],
            };
            for v in values.iter().filter(|v| !allowed.contains(v)) {
                problems.push(format!(
                    "{} has entitlement {key} = `{v}`, allowed: {allowed:?}{}",
                    app.display(),
                    at(
                        project_file,
                        &["isolation".into(), "entitlements".into(), key.clone()],
                        None
                    )
                ));
            }
        }
    }
    Ok(problems)
}

fn report(ctx: &Ctx, steps: &[StepResult], ok: bool) -> Result<()> {
    if ctx.json {
        crate::output::print_json(&json!({ "ok": ok, "steps": steps }))?;
        return Ok(());
    }
    let times: Vec<String> = steps
        .iter()
        .map(|s| {
            format!(
                "{} {}",
                short(&s.step),
                human_duration(Duration::from_millis(s.duration_ms))
            )
        })
        .collect();
    if ok {
        println!("PASS: check · {}", times.join(" · "));
        for note in steps.iter().filter_map(|s| s.note.as_ref()) {
            println!("  {note}");
        }
        return Ok(());
    }
    let failed = steps.iter().find(|s| !s.ok).expect("a step failed");
    println!(
        "FAIL: check · {} failed after {}",
        failed.step,
        human_duration(Duration::from_millis(failed.duration_ms))
    );
    for line in &failed.summary {
        println!("  {line}");
    }
    if let Some(note) = &failed.note {
        println!("  {note}");
    }
    if let Some(log) = &failed.log {
        println!("  log: {}", log.display());
    }
    Ok(())
}

fn short(step: &str) -> &str {
    step.split_whitespace().next().unwrap_or(step)
}
