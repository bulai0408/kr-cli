//! Tests named on the command line: `kr run --only` (ADR 0035). The first device lists
//! what the filters select; kr splits that into parts and reports one item per class.
//! Every test named must run and pass: nothing is run again, nothing is left to decide.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Args;
use jiff::Timestamp;
use kr_config::{DEFAULT_DEVICE, DEFAULT_TIMEOUT, ProjectConfig};
use kr_events::{Event, EventKind};
use kr_resource::Resource;
use kr_run::Final;
use kr_run::parts::{PartEnd, PartOf, most_lanes, split, unaccounted};
use kr_sim::{Simctl, existing_and_planned};
use kr_xcode::{Enumeration, XcTestRun, selects};
use serde_json::json;

use super::{ItemResult, Part, Shared, WorkItem, XctestRun, end_part, ensure_products, evidence};
use crate::commands::pool;
use crate::output::BadArguments;
use crate::{Ctx, Loaded};

/// The `kind` of an item of named tests, next to "scenario" and "suite".
pub(crate) const KIND: &str = "tests";

/// How long a test without history is taken to last when none of its target has any.
const UNKNOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Default, Args)]
pub struct NamedArgs {
    /// Run just these tests, whether or not .kr.toml lists them: a test target, class or
    /// method, as `xcodebuild -only-testing` takes it (repeatable). Uses the project's
    /// scheme. Every test selected must run and pass: a skipped one fails, and a failed
    /// one is not run again.
    #[arg(
        long,
        value_name = "TARGET[/CLASS[/METHOD]]",
        value_parser = filter,
        conflicts_with_all = ["targets", "changed", "also", "explain", "decide"]
    )]
    only: Vec<String>,

    /// With --only: run on any pool device of this kind from [simulators.devices].
    /// Default: `default`.
    #[arg(long, conflicts_with_all = ["name", "device"])]
    kind: Option<String>,

    /// With --only: run on this pool device and no other; wait for it when busy.
    #[arg(long, conflicts_with = "device")]
    name: Option<String>,

    /// With --only: the task name shown in `kr queue`. Default: `run --only <first> +N`.
    #[arg(long)]
    task: Option<String>,

    /// With --only: run the tests of this `.xctestrun`, which `xcodebuild
    /// build-for-testing` left with its products, instead of building the project's
    /// scheme. Whether they are current and how they are signed is up to you; kr checks
    /// before each part that they are still the same.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["remote", "device"])]
    xctestrun: Option<PathBuf>,
}

fn filter(text: &str) -> Result<String, String> {
    if text.split('/').any(|part| part.trim().is_empty()) {
        return Err("write it as Target, Target/Class or Target/Class/method".to_owned());
    }
    Ok(text.to_owned())
}

impl NamedArgs {
    /// The same arguments, for the kr of a remote machine.
    pub fn flags(&self) -> Vec<String> {
        let only = self.only.iter().map(|f| ("--only", f));
        let kind = self.kind.iter().map(|k| ("--kind", k));
        let name = self.name.iter().map(|n| ("--name", n));
        let task = self.task.iter().map(|t| ("--task", t));
        only.chain(kind)
            .chain(name)
            .chain(task)
            .flat_map(|(flag, value)| [flag.to_owned(), value.clone()])
            .collect()
    }

    /// What was asked for, or `None` without `--only`. `device`: the real device to run on.
    pub fn resolve(
        &self,
        project: &ProjectConfig,
        device: Option<&str>,
        cwd: &Path,
    ) -> Result<Option<Named>> {
        let Some(first) = self.only.first() else {
            // Not clap's `requires`: it lets them pass next to a scenario, which `--only`
            // conflicts with.
            let alone = [
                ("--kind", self.kind.is_some()),
                ("--name", self.name.is_some()),
                ("--task", self.task.is_some()),
                ("--xctestrun", self.xctestrun.is_some()),
            ];
            if let Some((flag, _)) = alone.iter().find(|(_, given)| *given) {
                return Err(BadArguments(format!(
                    "{flag} goes with --only; a scenario or suite has its device in .kr.toml"
                ))
                .into());
            }
            return Ok(None);
        };
        let kinds = &project.simulators.devices;
        let kind = match (&self.name, &self.kind, device) {
            (Some(name), ..) => {
                let of_kind = |kind: &&String| project.device_number(kind, name).is_some();
                let Some(kind) = kinds.keys().find(of_kind) else {
                    return Err(pool::no_such_device("name", name).into());
                };
                kind.clone()
            }
            (None, kind, device) => {
                let kind = kind.as_deref().unwrap_or(DEFAULT_DEVICE);
                if device.is_none() && !kinds.contains_key(kind) {
                    return Err(pool::unknown_kind(project, kind).into());
                }
                kind.to_owned()
            }
        };
        if let Some(file) = &self.xctestrun {
            let is = file.extension().is_some_and(|x| x == "xctestrun")
                && XcTestRun::read(&cwd.join(file)).is_ok_and(|run| !run.targets.is_empty());
            if !is {
                return Err(BadArguments(format!(
                    "{} is no .xctestrun file; `xcodebuild build-for-testing` leaves one in its Build/Products",
                    file.display()
                ))
                .into());
            }
        } else if project.project.scheme.is_none() {
            bail!("--only needs [project].scheme in .kr.toml: the scheme that builds the tests");
        }
        let mut only: Vec<String> = Vec::new();
        for filter in &self.only {
            if !only.contains(filter) {
                only.push(filter.clone());
            }
        }
        let task = self.task.clone().unwrap_or_else(|| match only.len() {
            1 => format!("run --only {first}"),
            n => format!("run --only {first} +{}", n - 1),
        });
        let place = |flag: &str, value: &str| format!(" {flag} {}", quoted(value));
        let xctestrun = self.xctestrun.as_ref();
        let products = xctestrun.map(|file| place("--xctestrun", &file.display().to_string()));
        Ok(Some(Named {
            only,
            kind,
            xctestrun: xctestrun.map(|file| cwd.join(file)),
            again: products.unwrap_or_default()
                + &match (&self.name, &self.kind, device) {
                    (Some(name), ..) => place("--name", name),
                    (_, Some(kind), _) => place("--kind", kind),
                    (.., Some(device)) => place("--device", device),
                    _ => String::new(),
                },
            device: self.name.clone(),
            task,
        }))
    }
}

/// `text` as one word of a shell command.
fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/_-.".contains(c);
    if text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The tests a run was asked for by name.
#[derive(Debug, Clone)]
pub(crate) struct Named {
    /// `-only-testing` identifiers, as given.
    pub(crate) only: Vec<String>,
    /// Pool device kind.
    pub(crate) kind: String,
    /// The one pool device it may run on.
    pub(crate) device: Option<String>,
    /// Shown in `kr queue`.
    pub(crate) task: String,
    /// The products to run, instead of building them: an absolute `.xctestrun` path.
    pub(crate) xctestrun: Option<PathBuf>,
    /// The other flags of a command that runs tests there again, with a space before them.
    again: String,
}

impl Named {
    /// Before anything is built: the one pool device asked for exists and works, as for
    /// `kr pool lease --name`.
    pub(super) fn check_device(
        &self,
        ctx: &Ctx,
        loaded: &Loaded,
        project: &ProjectConfig,
    ) -> Result<()> {
        let Some(name) = &self.device else {
            return Ok(());
        };
        let runner = ctx.runner()?;
        let simctl = Simctl::new(runner.as_ref(), loaded.developer_dir(ctx)?);
        let pool = existing_and_planned(project, &simctl.runtimes()?, &simctl.devices()?)?;
        let Some(device) = pool.iter().find(|d| d.name == *name) else {
            return Err(pool::no_such_device("name", name).into());
        };
        if device.udid.is_none() || device.issue.is_some() {
            bail!("{name} cannot be used; run `kr pool sync` and `kr doctor`");
        }
        Ok(())
    }

    /// One part per filter, for a run that ends before a device could list the tests.
    pub(super) fn unlisted(&self) -> Vec<Part> {
        self.only
            .iter()
            .enumerate()
            .map(|(n, filter)| Part::whole((n, self.item(filter, Vec::new(), None))))
            .collect()
    }

    fn item(&self, name: &str, tests: Vec<String>, missing: Option<String>) -> WorkItem {
        WorkItem {
            name: name.to_owned(),
            kind: KIND,
            device: Some(self.kind.clone()),
            // The only build of such a run.
            job: 0,
            only: tests.clone(),
            skip: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
            tests: Some(tests),
            missing,
        }
    }

    /// Notes for an item that failed: how to run just what failed again, and whether the
    /// load may be why. kr does neither by itself.
    pub(super) fn advise(&self, r: &mut ItemResult) {
        if r.passed || r.parts.is_empty() || r.kr_error.is_some() {
            return;
        }
        let failed = r.cases.iter().filter(|c| c.outcome == Final::Failed);
        let mut again: Vec<&str> = failed.map(|c| c.id.as_str()).collect();
        let lost = r.proof.iter().filter(|p| !p.ran);
        let lost: Vec<&str> = lost.map(|p| p.test.as_str()).collect();
        match (again.is_empty(), lost.is_empty()) {
            // Its passes do not count either.
            _ if r.products_changed.is_some() => again = vec![&r.name],
            // Some were skipped: running them there again changes nothing.
            (true, true) => return,
            (true, false) => again.push(&r.name),
            (false, _) => again.extend(lost),
        }
        let only: Vec<String> = again
            .iter()
            .map(|id| format!("--only {}", quoted(id)))
            .collect();
        let known = |at: &str| r.load.as_ref().is_some_and(|load| !load[at].is_null());
        if r.products_changed.is_some() {
            // Known why, and not the load.
        } else if let Some(high) = &r.high_load {
            let note = format!("the load was high while it ran ({high}); it may be why");
            r.notes.push(note);
        } else if known("start") && known("end") {
            r.notes
                .push("the load was not high while it ran".to_owned());
        }
        r.notes.push(format!(
            "{}{}{}",
            evidence::AGAIN,
            only.join(" "),
            self.again
        ));
    }
}

/// The test target of a filter or a test.
fn target_of(name: &str) -> &str {
    name.split('/').next().unwrap_or(name)
}

/// The class of a test: "Target/Class" for "Target/Class/test()".
fn class_of(test: &str) -> &str {
    test.rsplit_once('/').map_or(test, |(class, _)| class)
}

/// The classes that `only` names tests of, in its order, each with all its tests that any
/// filter selects from the `listed` ones, in their order. A filter that selects none
/// stands for itself, with no tests.
fn classes<'a>(only: &'a [String], listed: &'a [String]) -> Vec<(&'a str, Vec<String>)> {
    let picked = |id: &&String| only.iter().any(|filter| selects(filter, id));
    let mut classes: Vec<(&str, Vec<String>)> = Vec::new();
    for filter in only {
        let mut selected = listed.iter().filter(|id| selects(filter, id)).peekable();
        if selected.peek().is_none() {
            classes.push((filter, Vec::new()));
        }
        for class in selected.map(|id| class_of(id)) {
            if classes.iter().all(|(other, _)| *other != class) {
                let tests = listed.iter().filter(picked);
                let tests = tests.filter(|id| class_of(id) == class);
                classes.push((class, tests.cloned().collect()));
            }
        }
    }
    classes
}

/// What the names turned out to be, once a device has listed them.
#[derive(Debug)]
pub(super) struct Listed {
    /// The classes, in the order of the names.
    pub(super) items: Vec<String>,
    /// The tests of each part of them.
    pub(super) parts: Vec<(PartOf, Vec<String>)>,
    /// The tests named with their class or target that the scheme or test plan leaves out.
    pub(super) disabled: Vec<String>,
}

/// Lists the named tests on `device` and splits them into parts. A filter that selects
/// nothing, or a list kr cannot get, becomes an item that fails and says so. Empty after
/// a stop signal. Also returns how many lanes the run may use for them.
pub(super) fn plan(
    s: &Shared<'_>,
    named: &Named,
    device: (&str, &str),
) -> Result<(Vec<Part>, usize)> {
    let listed = match list(s, named, device) {
        Ok(listed) => listed,
        Err(_) if kr_exec::stop_signal().is_some() => {
            for part in named.unlisted() {
                end_part(s, &part, PartEnd::Interrupted)?;
            }
            return Ok((Vec::new(), 1));
        }
        Err(e) => Err(format!("{e:#}")),
    };
    let items: Vec<WorkItem> = match &listed {
        Err(why) => named
            .only
            .iter()
            .map(|filter| named.item(filter, Vec::new(), Some(why.clone())))
            .collect(),
        Ok(list) => classes(&named.only, &list.enabled)
            .into_iter()
            .map(|(name, tests)| {
                let missing = tests.is_empty().then(|| why_missing(name, list));
                named.item(name, tests, missing)
            })
            .collect(),
    };
    let disabled: Vec<String> = listed
        .iter()
        .flat_map(|list| &list.disabled)
        .cloned()
        .collect();
    let history = durations(s, device.0);
    let estimate = |test: &String| {
        let known = history.get(test).copied();
        // Not of the whole project: unit tests take milliseconds, UI tests many seconds.
        let alike = || {
            history
                .iter()
                .filter(|(other, _)| target_of(other) == target_of(test))
        };
        known.unwrap_or_else(|| median(alike().map(|(_, d)| *d)).unwrap_or(UNKNOWN))
    };
    let tests: Vec<Vec<(String, Duration)>> = items
        .iter()
        .map(|item| item.only.iter().map(|t| (t.clone(), estimate(t))).collect())
        .collect();
    // Of one device that was asked for by name, the pool has just that; a real one has none.
    let pool = s.pool.get().map_or(&[][..], |pool| pool);
    let devices = kr_sim::candidates(pool, &named.kind).len();
    let capacity = s.loaded.capacity(Resource::Sim, s.runner)? as usize;
    let total = tests.iter().flatten().map(|t| t.1).sum();
    let lanes = most_lanes(capacity, devices, total);
    let planned = split(tests, lanes);
    let once = s.listed.set(Listed {
        items: items.iter().map(|i| i.name.clone()).collect(),
        parts: planned.iter().map(|p| (p.of, p.tests.clone())).collect(),
        disabled: disabled.clone(),
    });
    once.expect("a run lists its tests once");
    s.loaded.events().append(&Event::now(
        s.run_id,
        s.loaded.project(),
        EventKind::PartsPlanned,
        json!({
            "tests": items.iter().map(|i| i.only.len()).sum::<usize>(),
            "lanes": lanes,
            "parts": planned.iter().filter(|p| !p.tests.is_empty()).map(|p| json!({
                "item": items[p.of.item].name,
                "part": p.of.index + 1,
                "parts": p.of.count,
                "tests": p.tests,
                "estimate_ms": p.estimate.as_millis() as u64,
            })).collect::<Vec<_>>(),
            "missing": items.iter().filter(|i| i.missing.is_some()).map(|i| &i.name).collect::<Vec<_>>(),
            "disabled": disabled,
        }),
    ))?;
    let parts = planned.into_iter().map(|p| Part {
        item: items[p.of.item].clone(),
        of: p.of,
        only: p.tests,
        estimate: Some(p.estimate),
    });
    Ok((parts.collect(), lanes))
}

/// What the device lists for the filters, or why it lists nothing.
fn list(
    s: &Shared<'_>,
    named: &Named,
    device: (&str, &str),
) -> Result<Result<Enumeration, String>> {
    let item = named.item(&named.only[0], Vec::new(), None);
    if let Err(why) = ensure_products(s, &item) {
        return Ok(Err(why));
    }
    let log = s
        .root
        .join(evidence::run_dir(s.run_id))
        .join("enumerate.log");
    let run = XctestRun::new(s, &s.jobs[item.job], Some(device), item.timeout)?;
    // By target, not by the names themselves: listing, Xcode 27.3 does not know the ID of a
    // test with arguments ("T/Suite/fails(n:)"), which it runs well enough.
    let targets: BTreeSet<&str> = named.only.iter().map(|f| target_of(f)).collect();
    let filters: Vec<String> = targets
        .iter()
        .map(|target| format!("-only-testing:{target}"))
        .collect();
    let (mut list, out) = run.enumerate(&filters, &log)?;
    // Once each, however many test plans have it.
    let mut known = BTreeSet::new();
    list.enabled.retain(|id| known.insert(id.clone()));
    // Of the disabled ones, those the names are about: xcodebuild may count in all it was
    // not asked to list.
    let named = |id: &String| named.only.iter().any(|filter| selects(filter, id));
    list.disabled
        .retain(|id| named(id) && known.insert(id.clone()));
    Ok(if out.timed_out {
        Err(format!(
            "xcodebuild did not list the tests in time (log: {})",
            log.display()
        ))
    } else if let Some(error) = list.errors.first() {
        Err(format!("xcodebuild could not list the tests: {error}"))
    } else if !out.success() {
        Err(format!(
            "xcodebuild could not list the tests: it {} (log: {})",
            match out.status {
                Some(code) => format!("exited {code}"),
                None => "was killed".to_owned(),
            },
            log.display()
        ))
    } else if list.enabled.is_empty() && list.disabled.is_empty() {
        Err(format!(
            "xcodebuild listed no tests at all (log: {})",
            log.display()
        ))
    } else {
        Ok(list)
    })
}

fn why_missing(filter: &str, list: &Enumeration) -> String {
    if list.disabled.iter().any(|id| selects(filter, id)) {
        return format!("`{filter}` is disabled in the scheme or test plan");
    }
    let similar: Vec<String> = similar(filter, &list.enabled)
        .iter()
        .map(|name| format!("`{name}`"))
        .collect();
    if similar.is_empty() {
        format!("`{filter}` selects no test on the device")
    } else {
        format!(
            "`{filter}` selects no test on the device; did you mean {}?",
            similar.join(" or ")
        )
    }
}

/// Up to three names of `listed` that `filter`, which selects none, may have been meant to
/// be: tests of its class; a test of that name elsewhere; a class of about that name.
fn similar<'a>(filter: &str, listed: &'a [String]) -> Vec<&'a str> {
    let bare = |name: &str| name.split('(').next().unwrap_or(name).to_owned();
    let last = |name: &str| bare(name.rsplit('/').next().unwrap_or(name));
    let near = |a: &str, b: &str| {
        strsim::normalized_damerau_levenshtein(&a.to_lowercase(), &b.to_lowercase())
    };
    let of_class = |id: &&String| class_of(id) == class_of(filter);
    let mut found: Vec<(f64, &str)> = if listed.iter().any(|id| of_class(&id)) {
        let tests = listed.iter().filter(of_class);
        tests
            .map(|id| (near(&last(id), &last(filter)), id.as_str()))
            .collect()
    } else {
        let classes: BTreeSet<&str> = listed.iter().map(|id| class_of(id)).collect();
        // Without the target, which they share: a long one makes any two classes alike.
        let own = |name: &str| name.split_once('/').map_or("", |(_, own)| own).to_owned();
        let class = |name: &&str| {
            let near = |filter: &str| near(&own(name), &own(filter));
            near(filter).max(near(class_of(filter)))
        };
        let same_test = listed.iter().filter(|id| last(id) == last(filter));
        same_test
            .map(|id| (1.0, id.as_str()))
            .chain(classes.iter().map(|name| (class(name), *name)))
            .collect()
    };
    found.retain(|(score, _)| *score >= 0.6);
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().take(3).map(|(_, name)| name).collect()
}

/// Mean duration of each test's last five passes in the past 14 days, on devices like
/// `device`: of its kind for a pool device, that device itself for a real one.
fn durations(s: &Shared<'_>, device: &str) -> BTreeMap<String, Duration> {
    let kind_of = |name: &str| {
        let kinds = &s.project.simulators.devices;
        kinds
            .keys()
            .find(|kind| s.project.device_number(kind, name).is_some())
    };
    let alike =
        |other: &str| other == device || kind_of(device).is_some_and(|k| kind_of(other) == Some(k));
    let since = Timestamp::now() - jiff::SignedDuration::from_hours(24 * 14);
    let mut all: BTreeMap<String, Vec<Duration>> = BTreeMap::new();
    for e in s.loaded.events().read_since(since).unwrap_or_default() {
        if e.kind != EventKind::ItemEnd
            || e.fields["products_changed"].is_string()
            || e.project.as_deref() != s.loaded.project()
            || !e.fields["device"].as_str().is_some_and(alike)
        {
            continue;
        }
        for case in e.fields["cases"].as_array().into_iter().flatten() {
            if case["outcome"] == "passed"
                && let (Some(id), Some(took)) = (case["id"].as_str(), case["duration_s"].as_f64())
                && let Ok(took) = Duration::try_from_secs_f64(took)
            {
                all.entry(id.to_owned()).or_default().push(took);
            }
        }
    }
    all.into_iter()
        .map(|(id, passes)| {
            let recent = &passes[passes.len().saturating_sub(5)..];
            (id, recent.iter().sum::<Duration>() / recent.len() as u32)
        })
        .collect()
}

fn median(values: impl Iterator<Item = Duration>) -> Option<Duration> {
    let mut values: Vec<Duration> = values.collect();
    values.sort();
    values.get(values.len() / 2).copied()
}

/// Fails an item that passed if its parts together did not run exactly the tests the
/// device listed for it: a mistake in splitting them must not pass (ADR 0035 §5).
pub(super) fn all_listed_ran(mut r: ItemResult, listed: &[String]) -> ItemResult {
    if !r.passed {
        return r;
    }
    let ran: Vec<&str> = r.cases.iter().map(|c| c.id.as_str()).collect();
    let missed = unaccounted(listed.iter().map(String::as_str), ran.iter().copied());
    let extra = unaccounted(ran.iter().copied(), listed.iter().map(String::as_str));
    let problems: Vec<String> = [("not run", missed), ("run twice or not listed", extra)]
        .into_iter()
        .filter(|(_, tests)| !tests.is_empty())
        .map(|(what, tests)| {
            format!(
                "the parts did not add up to the {} listed tests; {what}: {}",
                listed.len(),
                tests.join(", ")
            )
        })
        .collect();
    if !problems.is_empty() {
        r.passed = false;
        r.summary = problems;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_selects_nothing_gets_the_ones_it_is_like() {
        let listed = strings(&[
            "T/LaunchUITests/testShowsGreeting()",
            "T/LaunchUITests/testFlakyOnce()",
            "T/SettingsUITests/testShowsVersion()",
            "T/Param/fails(n:)",
            "LongTargetName-iOS/Music/testPlays()",
            "LongTargetName-iOS/Photos/testOpens()",
        ]);
        for (filter, like) in [
            (
                "T/LaunchUITests/testShowsGreting",
                vec!["T/LaunchUITests/testShowsGreeting()"],
            ),
            ("T/Param/fail", vec!["T/Param/fails(n:)"]),
            (
                "T/Moved/testShowsVersion",
                vec!["T/SettingsUITests/testShowsVersion()"],
            ),
            ("T/LaunchUITest", vec!["T/LaunchUITests"]),
            ("LongTargetName-iOS/Zebra", vec![]),
            ("LongTargetName-iOS/Zebra/testRuns", vec![]),
            ("LongTargetName-iOS/Musik", vec!["LongTargetName-iOS/Music"]),
            ("T/LaunchUITests/testSomethingElseEntirely", vec![]),
            ("T/Zebra", vec![]),
        ] {
            assert_eq!(similar(filter, &listed), like, "{filter}");
        }
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn classes_come_in_the_order_of_the_filters_with_just_the_tests_they_select() {
        let listed = strings(&[
            "T/A/one()",
            "T/A/two()",
            "T/A/three()",
            "T/B/one()",
            "T/C/one()",
            "T/Outer/Inner/works()",
            "T/Param/fails(n:)",
            "T/free()",
        ]);
        let only = [
            "T/B",
            "T/Nope",
            "T/A/two",
            "T/A/one()",
            "T/Param/fails",
            "T/Outer",
            "T/free",
        ];
        assert_eq!(
            classes(&strings(&only), &listed),
            [
                ("T/B", strings(&["T/B/one()"])),
                ("T/Nope", vec![]),
                ("T/A", strings(&["T/A/one()", "T/A/two()"])),
                ("T/Param", strings(&["T/Param/fails(n:)"])),
                ("T/Outer/Inner", strings(&["T/Outer/Inner/works()"])),
                ("T", strings(&["T/free()"])),
            ]
        );
        let target = strings(&["T"]);
        let of_target = classes(&target, &listed);
        let count: usize = of_target.iter().map(|c| c.1.len()).sum();
        assert_eq!(count, listed.len());
    }
}
