//! Extra lanes of `kr run --only` (ADR 0035 §3): real kr processes with real slots, device
//! locks and queues. Only the commands they run (simctl, xcodebuild, xcresulttool) are
//! replayed, made up for each part from the recorded ones.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use kr_exec::{Recording, Written, read_recording};
use kr_run::parts::{Planned, split};
use serde_json::{Value, json};

const MANY: &str = "KrSampleUITests/ManyUITests";
const LAUNCH: &str = "KrSampleUITests/LaunchUITests";
const SETTINGS: &str = "KrSampleUITests/SettingsUITests";
/// The device the calls were recorded on.
const RECORDED: &str = "31038384-DFE3-45BC-8984-78A3857E5A5F";
const RUN_ID: &str = "01a2aca0-caef-72af-9a0a-85684174efdd";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn recordings(dir: &str) -> Vec<Recording> {
    let dir = root().join("tests/fixtures/run").join(dir);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files.iter().map(|f| read_recording(f).unwrap()).collect()
}

fn udid(device: usize) -> String {
    match device {
        1 => RECORDED.to_owned(),
        n => format!("00000000-0000-4000-8000-00000000000{n}"),
    }
}

fn device(n: usize) -> String {
    format!("KrSample-Verify-{n}")
}

/// The tests a run names, by class, and what happens to them.
#[derive(Clone)]
struct Tests {
    classes: Vec<(&'static str, Vec<String>)>,
    /// What history says of each test; it decides how the classes are split.
    estimate: Duration,
    /// How long a replayed test takes.
    takes: Duration,
    /// Lanes the run may use, for the same split as kr's.
    lanes: usize,
    failing: Vec<String>,
    /// Tests that are missing from the results.
    lost: Vec<String>,
    /// The files the parts wait for before they end: the first for as many parts as there
    /// are lanes, the next for as many again, the last for all others.
    until: Vec<PathBuf>,
    /// How long a device takes to shut down.
    shutdown: Duration,
}

impl Tests {
    /// Six tests of one class and two of each of two others.
    fn new(lanes: usize) -> Self {
        let of = |class: &str, names: &[&str]| -> Vec<String> {
            names.iter().map(|n| format!("{class}/test{n}()")).collect()
        };
        Self {
            classes: vec![
                (MANY, of(MANY, &["A", "B", "C", "D", "E", "F"])),
                (LAUNCH, of(LAUNCH, &["One", "Two"])),
                (SETTINGS, of(SETTINGS, &["One", "Two"])),
            ],
            estimate: Duration::from_secs(40),
            takes: Duration::from_millis(150),
            lanes,
            failing: Vec::new(),
            lost: Vec::new(),
            until: Vec::new(),
            shutdown: Duration::ZERO,
        }
    }

    /// Eight classes of two tests each: more parts than lanes, so there is always more to do.
    fn of_many_classes(lanes: usize) -> Self {
        let names = [
            MANY,
            LAUNCH,
            SETTINGS,
            "KrSampleUITests/PlanUITests",
            "KrSampleUITests/SkippedUITests",
            "KrSampleUITests/CrashUITests",
            "KrSampleUITests/AttachUITests",
            "KrSampleUITests/ChildUITests",
        ];
        let tests = |class: &str| {
            ["One", "Two"]
                .map(|n| format!("{class}/test{n}()"))
                .to_vec()
        };
        Self {
            classes: names.map(|class| (class, tests(class))).to_vec(),
            ..Self::new(lanes)
        }
    }

    fn all(&self) -> Vec<String> {
        self.classes.iter().flat_map(|c| c.1.clone()).collect()
    }

    fn parts(&self) -> Vec<Planned<String>> {
        let estimated = |tests: &Vec<String>| -> Vec<(String, Duration)> {
            tests.iter().map(|t| (t.clone(), self.estimate)).collect()
        };
        let items = self.classes.iter().map(|c| estimated(&c.1)).collect();
        split(items, self.lanes)
    }

    fn args(&self) -> Vec<&'static str> {
        let only = self.classes.iter().flat_map(|c| ["--only", c.0]);
        std::iter::once("run").chain(only).collect()
    }

    /// Every call a run of them can make, on whichever device each part lands.
    fn recordings(&self) -> Vec<Recording> {
        let mut recs: Vec<Recording> = recordings("gate-default");
        recs.retain(|r| !r.args.iter().any(|a| a == "test-without-building"));
        recs.retain(|r| r.args.first().is_none_or(|a| a != "xcresulttool"));
        recs.retain(|r| !r.args.iter().any(|a| a.starts_with("nm -U")));
        recs.extend(recordings("named/symbols"));
        for r in &mut recs {
            r.repeats = true;
            if r.args.iter().any(|a| a == "shutdown") {
                r.duration_ms = Some(self.shutdown.as_millis() as u64);
            }
            if r.args
                .starts_with(&["simctl".into(), "list".into(), "devices".into()])
            {
                r.stdout = with_devices(&r.stdout);
            }
        }
        let boots: Vec<Recording> = recs
            .iter()
            .filter(|r| r.args.iter().any(|a| a == RECORDED))
            .cloned()
            .collect();
        for n in 2..=DEVICES {
            recs.extend(boots.iter().map(|r| on_device(r, n)));
        }

        let recorded = recordings("named/many");
        let kind = |what: &str| {
            let is = |r: &&Recording| r.args.iter().any(|a| a == what);
            recorded.iter().find(is).unwrap().clone()
        };
        let mut list = kind("-enumerate-tests");
        let enabled: Vec<Value> = self
            .all()
            .iter()
            .map(|t| json!({ "identifier": t }))
            .collect();
        list.stdout = json!({
            "errors": [],
            "values": [{ "enabledTests": enabled, "disabledTests": [], "testPlan": "KrSample" }],
        })
        .to_string();
        list.repeats = true;
        recs.extend((1..=DEVICES).map(|n| on_device(&list, n)));

        for (n, part) in self.parts().into_iter().enumerate() {
            let class = self.classes[part.of.item].0;
            let evidence = format!(
                "build/kr/evidence/{RUN_ID}/{}/part-{}",
                class.replace('/', "."),
                part.of.index + 1
            );
            let bundle = format!("{evidence}/run.xcresult");
            let failed = part.tests.iter().any(|t| self.failing.contains(t));
            let mut run = recorded[1].clone();
            run.args
                .retain(|a| !a.starts_with("-only-testing:") && !a.contains("run.xcresult"));
            assert_eq!(run.args.pop().unwrap(), "-resultBundlePath");
            let only = part.tests.iter().map(|t| format!("-only-testing:{t}"));
            run.args.extend(only);
            run.args
                .extend(["-resultBundlePath".into(), bundle.clone()]);
            run.status = Some(if failed { 65 } else { 0 });
            let round = (n / self.lanes).min(self.until.len().max(1) - 1);
            run.until = self.until.get(round).cloned();
            run.duration_ms = Some(self.takes.as_millis() as u64 * part.tests.len() as u64);
            run.writes = vec![Written {
                into: "-resultBundlePath".into(),
                name: "Info.plist".into(),
                text: String::new(),
            }];
            recs.extend((1..=DEVICES).map(|n| on_device(&run, n)));

            let mut results = kind("get");
            results.args = ["xcresulttool", "get", "test-results", "tests", "--path"]
                .map(str::to_owned)
                .to_vec();
            results.args.extend([bundle.clone(), "--compact".into()]);
            results.stdout = self.results(&part.tests);
            recs.push(results);

            let mut export = kind("export");
            let at = |flag: &str, args: &[String]| args.iter().position(|a| a == flag).unwrap();
            let (path, out) = (
                at("--path", &export.args),
                at("--output-path", &export.args),
            );
            export.args[path + 1] = bundle;
            export.args[out + 1] = format!("{evidence}/attachments");
            export.writes[0].text = "[]".into();
            recs.push(export);
        }
        recs
    }

    /// What xcresulttool says of a part.
    fn results(&self, tests: &[String]) -> String {
        let case = |test: &String| {
            let (target, rest) = test.split_once('/').unwrap();
            let failed = self.failing.contains(test);
            let message = json!({ "name": "asked to fail", "nodeType": "Failure Message" });
            json!({
                "name": rest.split_once('/').unwrap().1, "nodeType": "Test Case",
                "nodeIdentifier": rest, "durationInSeconds": self.estimate.as_secs_f64(),
                "nodeIdentifierURL": format!("test://com.apple.xcode/KrSample/{test}")
                    .trim_end_matches("()"),
                "result": if failed { "Failed" } else { "Passed" },
                "children": if failed { vec![message] } else { vec![] },
                "target": target,
            })
        };
        let ran = tests.iter().filter(|t| !self.lost.contains(t));
        let cases: Vec<Value> = ran.map(case).collect();
        let bundle = json!({
            "name": "KrSampleUITests", "nodeType": "UI test bundle", "children": cases,
            "nodeIdentifierURL": "test://com.apple.xcode/KrSample/KrSampleUITests",
        });
        json!({ "testNodes": [{ "name": "KrSample", "nodeType": "Test Plan", "children": [bundle] }] })
            .to_string()
    }
}

/// Pool devices of the sample here.
const DEVICES: usize = 4;

fn on_device(r: &Recording, n: usize) -> Recording {
    let mut r = r.clone();
    for a in &mut r.args {
        *a = a.replace(RECORDED, &udid(n));
    }
    r.stdout = r.stdout.replace(&device(1), &device(n));
    r
}

/// The recorded device list with as many pool devices as there are here.
fn with_devices(list: &str) -> String {
    let mut list: Value = serde_json::from_str(list).unwrap();
    for devices in list["devices"].as_object_mut().unwrap().values_mut() {
        let devices = devices.as_array_mut().unwrap();
        let Some(one) = devices.iter().find(|d| d["udid"] == RECORDED).cloned() else {
            continue;
        };
        devices.retain(|d| !d["name"].as_str().unwrap().starts_with("KrSample-Verify-"));
        for n in 1..=DEVICES {
            let mut d = one.clone();
            d["udid"] = json!(udid(n));
            d["name"] = json!(device(n));
            devices.push(d);
        }
    }
    list.to_string()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// One Mac: its slots, its pool and one worktree of the sample.
struct Mac {
    home: tempfile::TempDir,
    sim: usize,
    kr: PathBuf,
}

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Mac {
    fn new(sim: usize) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mac = Self {
            home,
            sim,
            kr: assert_cmd::cargo::cargo_bin("kr"),
        };
        mac.worktree("repo");
        mac
    }

    /// A worktree of the sample, with its products built.
    fn worktree(&self, name: &str) -> PathBuf {
        let repo = self.home.path().join(name);
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let config = std::fs::read_to_string(root().join("tests/sample/.kr.toml")).unwrap();
        let config = config.replace("count = 2", &format!("count = {DEVICES}"));
        std::fs::write(repo.join(".kr.toml"), config).unwrap();
        copy_dir(
            &root().join("tests/fixtures/xcode/products"),
            &repo.join("build/kr/DerivedData/Build/Products"),
        );
        repo
    }

    fn state(&self) -> PathBuf {
        self.home.path().join("state")
    }

    /// Each test passed before and took `tests.estimate`.
    fn remember(&self, tests: &Tests) {
        let cases: Vec<Value> = tests
            .all()
            .iter()
            .map(|t| json!({ "id": t, "outcome": "passed", "duration_s": tests.estimate.as_secs_f64() }))
            .collect();
        let end = json!({
            "ts": jiff::Timestamp::now(), "run_id": "019f0000-0000-7000-8000-000000000001",
            "project": "KrSample", "type": "item_end",
            "fields": { "item": "x", "kind": "tests", "device": device(1), "cases": cases },
        });
        let events = self.state().join("events");
        std::fs::create_dir_all(&events).unwrap();
        let day = jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date();
        std::fs::write(events.join(format!("{day}.ndjson")), format!("{end}\n")).unwrap();
    }

    fn command(&self, repo: &str, recs: &[Recording], args: &[&str]) -> std::process::Command {
        let dir = tempfile::tempdir_in(self.home.path()).unwrap().keep();
        let files: Vec<String> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let p = dir.join(format!("{i:03}.json"));
                std::fs::write(&p, serde_json::to_string(r).unwrap()).unwrap();
                p.display().to_string()
            })
            .collect();
        let mut cmd = std::process::Command::new(&self.kr);
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("KR_STATE_DIR", self.state())
            .env("NO_COLOR", "1")
            .env("KR_REPLAY", files.join(":"))
            .env("KR_APPLICATIONS", root().join("tests/fixtures/xcode/apps"))
            .env("KR_RESOURCES__BUILD", "1")
            .env("KR_RESOURCES__SIM", self.sim.to_string())
            .current_dir(self.home.path().join(repo))
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn start(&self, tests: &Tests, more: &[&str]) -> Child {
        let args = [&tests.args()[..], more].concat();
        self.command("repo", &tests.recordings(), &args)
            .spawn()
            .unwrap()
    }

    fn run(&self, tests: &Tests) -> Ran {
        self.remember(tests);
        finish(self.start(tests, &[]))
    }

    fn events(&self) -> Vec<Value> {
        let mut all = Vec::new();
        for e in std::fs::read_dir(self.state().join("events"))
            .into_iter()
            .flatten()
        {
            let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
            // The last line may still be being written.
            all.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok()),
            );
        }
        all
    }

    /// The fields of the events of `kind`, without the remembered run's and those about
    /// building.
    fn of(&self, kind: &str) -> Vec<Value> {
        let mut events = self.events();
        events.retain(|e| {
            let f = &e["fields"];
            e["type"] == kind && f["item"] != "x" && f["resource"] != "build"
        });
        events.iter().map(|e| e["fields"].clone()).collect()
    }

    fn wait_for(&self, what: &str, when: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !when(self) {
            assert!(
                Instant::now() < deadline,
                "{what} did not happen: {:#?}",
                self.events()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A file that is not there until [`Mac::go`] has been called with `n`.
    fn gate(&self, n: usize) -> PathBuf {
        self.home.path().join(format!("go-{n}"))
    }

    fn go(&self, n: usize) {
        std::fs::write(self.gate(n), "").unwrap();
    }

    /// Waits until as many tasks wait for a slot or a device.
    fn wait_for_waiters(&self, count: usize) {
        let pool = kr_resource::Pool::new(self.state().join("resources"));
        let sim = kr_resource::Resource::Sim;
        self.wait_for("somebody waits", |_| {
            let queued = pool.status(sim, self.sim as u32).unwrap().waiters.len();
            queued + pool.aside(sim).unwrap().len() >= count
        });
    }

    /// The items of the last run by name, from its `result.json`.
    fn result(&self) -> BTreeMap<String, Value> {
        let dir = self.home.path().join("repo/build/kr/evidence");
        let runs = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
        let text = std::fs::read(runs.max().unwrap().join("result.json")).unwrap();
        let result: Value = serde_json::from_slice(&text).unwrap();
        let items = result["items"].as_array().unwrap().iter();
        items
            .map(|i| (i["name"].as_str().unwrap().to_owned(), i.clone()))
            .collect()
    }
}

fn finish(child: Child) -> Ran {
    let out = child.wait_with_output().unwrap();
    Ran {
        code: out.status.code(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

/// How many of `spans` (start, end) there are at once, at most.
fn at_once(spans: &[(jiff::Timestamp, jiff::Timestamp)]) -> usize {
    let at = |t: jiff::Timestamp| spans.iter().filter(|s| s.0 <= t && t < s.1).count();
    spans.iter().map(|s| at(s.0)).max().unwrap_or(0)
}

/// When each part of an item ran, and where.
fn parts(item: &Value) -> Vec<(String, (jiff::Timestamp, jiff::Timestamp))> {
    let time = |v: &Value| v.as_str().unwrap().parse().unwrap();
    let parts = item["parts"].as_array().unwrap().iter();
    parts
        .map(|p| {
            let device = p["device"].as_str().unwrap().to_owned();
            (device, (time(&p["started"]), time(&p["ended"])))
        })
        .collect()
}

fn ids(item: &Value, outcome: &str) -> Vec<String> {
    let cases = item["cases"].as_array().unwrap().iter();
    let mut ids: Vec<String> = cases
        .filter(|c| c["outcome"] == outcome)
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_class_is_split_over_several_simulators_and_passes_only_as_a_whole() {
    let mac = Mac::new(6);
    let tests = Tests::new(3);
    let ran = mac.run(&tests);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 3/3 PASS"), "{}", ran.out);
    let plan = &mac.of("parts_planned")[0];
    assert_eq!(plan["lanes"], 3, "half of 6");
    let result = mac.result();
    let many = parts(&result[MANY]);
    assert_eq!(many.len(), 2, "400 s are worth more than one device");
    // Every test once, whichever device ran it.
    for (class, tests) in &tests.classes {
        assert_eq!(ids(&result[*class], "passed"), *tests);
    }
    // Several at once, never two on one device, never more than half the slots.
    let all: Vec<_> = result.values().flat_map(parts).collect();
    let spans = |device: Option<&str>| -> Vec<_> {
        let of = all.iter().filter(|p| device.is_none_or(|d| p.0 == d));
        of.map(|p| p.1).collect()
    };
    assert!((2..=3).contains(&at_once(&spans(None))), "{all:?}");
    for n in 1..=DEVICES {
        assert!(at_once(&spans(Some(&device(n)))) <= 1, "{all:?}");
    }
    // Only the first lane queued.
    let slots = mac.of("slot_acquired");
    let extra: Vec<bool> = slots.iter().map(|f| f["extra"] == true).collect();
    assert_eq!(extra, [false, true, true]);
    assert_eq!(mac.of("queue_start").len(), 1);
    assert!(slots.iter().all(|f| f["kind"] == "default"), "{slots:?}");
    assert_eq!(
        slots[1]["task"],
        format!("run --only {MANY} +2 (extra lane 2)")
    );
}

#[test]
fn a_failure_or_a_test_that_did_not_run_on_any_device_fails_its_class() {
    let mut tests = Tests::new(3);
    let failing = format!("{MANY}/testF()");
    let lost = format!("{LAUNCH}/testTwo()");
    tests.failing = vec![failing.clone()];
    tests.lost = vec![lost.clone()];
    let mac = Mac::new(6);
    let ran = mac.run(&tests);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 1/3 PASS"), "{}", ran.out);
    let result = mac.result();
    assert_eq!(ids(&result[MANY], "failed"), [failing]);
    assert_eq!(ids(&result[MANY], "passed").len(), 5);
    assert_eq!(ids(&result[LAUNCH], "not_run"), [lost]);
    assert_eq!(result[SETTINGS]["passed"], true);
}

#[test]
fn an_extra_simulator_that_does_not_boot_costs_time_and_no_verdict() {
    let tests = Tests::new(3);
    let mut recs = tests.recordings();
    for r in &mut recs {
        let boots = r.args.iter().any(|a| a == "bootstatus");
        if boots && !r.args.iter().any(|a| *a == udid(1)) {
            r.status = Some(1);
        }
    }
    let mac = Mac::new(6);
    mac.remember(&tests);
    let ran = finish(mac.command("repo", &recs, &tests.args()).spawn().unwrap());
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert!(ran.err.contains("lane failed"), "{}", ran.err);
    let devices: Vec<String> = mac.result().values().flat_map(parts).map(|p| p.0).collect();
    assert!(devices.iter().all(|d| *d == device(1)), "{devices:?}");
}

#[test]
fn a_crash_on_one_lane_fails_what_ran_there_and_the_others_do_the_rest() {
    let mut tests = Tests::new(3);
    // Long enough for every lane to get something to do.
    tests.takes = Duration::from_millis(500);
    let mut recs = tests.recordings();
    for r in &mut recs {
        // Whatever runs on the second device.
        let runs = r.args.iter().any(|a| a == "-resultBundlePath");
        r.panics = runs && r.args.iter().any(|a| *a == format!("id={}", udid(2)));
    }
    let mac = Mac::new(6);
    mac.remember(&tests);
    let ran = finish(mac.command("repo", &recs, &tests.args()).spawn().unwrap());
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 2/3 PASS"), "{}", ran.out);
    let result = mac.result();
    let crashed: Vec<&Value> = result.values().filter(|i| i["passed"] == false).collect();
    assert_eq!(crashed.len(), 1);
    assert!(
        crashed[0]["kr_error"]
            .as_str()
            .unwrap()
            .contains("panicked")
    );
    // All its tests are accounted for, though another part of it may have passed.
    let name = crashed[0]["name"].as_str().unwrap();
    let class = tests.classes.iter().find(|c| c.0 == name).unwrap();
    assert_eq!(ids(crashed[0], "not_run"), class.1);
}

/// Whatever runs tests on device `n` really runs `script` until `until` is there.
fn really(recs: &mut [Recording], n: usize, script: &str, until: PathBuf) {
    let on = format!("id={}", udid(n));
    let runs = |r: &&mut Recording| {
        r.args.contains(&on) && r.args.iter().any(|a| a == "-resultBundlePath")
    };
    for r in recs.iter_mut().filter(runs) {
        r.really = Some(script.to_owned());
        r.until = Some(until.clone());
    }
}

#[test]
fn a_lane_that_crashes_gives_back_only_once_its_command_is_gone() {
    // It ignores SIGTERM and says until when it ran, for 40 s at most.
    let mut tests = Tests::new(2);
    tests.takes = Duration::from_millis(500);
    let mac = Mac::new(4);
    let ran_until = mac.home.path().join("ran-until");
    let script = format!(
        "trap '' TERM; for i in $(seq 400); do : > '{}'; sleep 0.1; done",
        ran_until.display()
    );
    let mut recs = tests.recordings();
    really(&mut recs, 2, &script, mac.gate(1));
    for r in recs.iter_mut().filter(|r| r.really.is_some()) {
        r.panics = true;
    }
    mac.remember(&tests);
    // As in another kr: 5 s until SIGKILL.
    let child = mac
        .command("repo", &recs, &tests.args())
        .env("KR_INNER", "1")
        .spawn()
        .unwrap();
    mac.wait_for("it runs", |_| ran_until.exists());
    let crashed = jiff::Timestamp::now();
    mac.go(1);
    let ran = finish(child);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.err.contains("panics"), "{}", ran.err);

    let ran_until = std::fs::metadata(&ran_until).unwrap().modified().unwrap();
    let ran_until = jiff::Timestamp::try_from(ran_until).unwrap();
    let after = |t: jiff::Timestamp| t.duration_since(crashed).as_secs_f64();
    assert!(
        after(ran_until) > 4.0,
        "it went on for {}",
        after(ran_until)
    );
    let events = mac.events();
    let released = |kind: &str| {
        let is = |e: &&Value| {
            e["type"] == kind && (e["fields"]["udid"] == udid(2) || kind == "slot_released")
        };
        let ends = events.iter().filter(is);
        ends.map(|e| {
            e["ts"]
                .as_str()
                .unwrap()
                .parse::<jiff::Timestamp>()
                .unwrap()
        })
        .max()
        .unwrap()
    };
    assert!(released("sim_released") > ran_until);
    assert!(released("slot_released") > ran_until);
    nothing_is_held(&mac);
}

#[test]
fn a_lane_that_cannot_end_its_command_keeps_its_simulator_and_the_others_do_the_rest() {
    let mut tests = Tests::of_many_classes(2);
    // So that there is still something to do when kr gives up on it, after 5 s.
    tests.takes = Duration::from_secs(1);
    let mac = Mac::new(4);
    let mut recs = tests.recordings();
    really(&mut recs, 2, "sleep 20", mac.gate(1));
    for r in recs.iter_mut().filter(|r| r.really.is_some()) {
        r.stays = true;
    }
    mac.go(1);
    mac.remember(&tests);
    let ran = finish(mac.command("repo", &recs, &tests.args()).spawn().unwrap());
    // The results are all there and true. What kr cannot give back is worth a warning only.
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert!(ran.err.contains("lane failed"), "{}", ran.err);
    assert!(ran.err.contains("after SIGKILL"), "{}", ran.err);
    // Every test ran, and only one part on that device.
    let result = mac.result();
    assert_eq!(result.len(), tests.classes.len());
    assert!(result.values().all(|i| i["passed"] == true), "{result:?}");
    let on_two = |e: &Value| e["device"] == device(2);
    assert_eq!(result.values().filter(|i| on_two(i)).count(), 1);

    // kr asked it to shut down all the same, but never said that it was free.
    assert_eq!(mac.of("sim_leased").len(), 2);
    let released = mac.of("sim_released");
    assert_eq!(released.len(), 1, "{released:?}");
    assert!(!on_two(&released[0]));
    assert_eq!(mac.of("slot_released").len(), 1);
    // The system freed them when kr ended.
    nothing_is_held(&mac);
}

#[test]
fn the_simulator_and_the_slot_of_a_killed_run_are_not_free_while_its_tests_go_on() {
    // The next one lacks the slot or, with a second slot, only the device.
    for sim in [1, 2] {
        let mac = Mac::new(sim);
        let mut tests = Tests::new(1);
        let mut recs = tests.recordings();
        let runs = mac.home.path().join("runs");
        // 40 s at most, or until its directory is gone. A `kr lock sim` in it does not wait for
        // the slot around it.
        let script = format!(
            "'{kr}' lock sim --max-hold 20s -- true; echo $$ > '{runs}'; for i in $(seq 400); do [ -e '{gate}' ] && break; [ -e '{runs}' ] || break; sleep 0.1; done",
            kr = mac.kr.display(),
            runs = runs.display(),
            gate = mac.gate(1).display()
        );
        for n in 1..=DEVICES {
            really(&mut recs, n, &script, mac.gate(9));
        }
        mac.remember(&tests);
        let mut run = mac.command("repo", &recs, &tests.args()).spawn().unwrap();
        mac.wait_for("it runs", |_| runs.exists());
        run.kill().unwrap();
        run.wait().unwrap();
        let device = mac.of("sim_leased")[0]["device"]
            .as_str()
            .unwrap()
            .to_owned();

        tests.takes = Duration::ZERO;
        let name = ["pool", "lease", "--name", &device, "--task", "next"];
        let args = [&name[..], &["--", "sh", "-c", "exit 7"]].concat();
        let next = mac.command("repo", &tests.recordings(), &args);
        let next = { next }.spawn().unwrap();
        mac.wait_for("it is told", |m| !m.of("slot_orphaned").is_empty());
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(mac.of("sim_leased").len(), 1);
        mac.go(1);
        let ended = Instant::now();
        let next = finish(next);
        assert_eq!(next.code, Some(7), "{}", next.err);
        assert!(ended.elapsed() < Duration::from_secs(10));
        assert_eq!(mac.of("slot_left").len(), 2);
        nothing_is_held(&mac);
    }
}

#[test]
fn what_the_only_lane_cannot_run_after_a_command_it_cannot_end_did_not_run() {
    let mut tests = Tests::new(1);
    tests.takes = Duration::ZERO;
    let mac = Mac::new(1);
    let mut recs = tests.recordings();
    for n in 1..=DEVICES {
        really(&mut recs, n, "sleep 20", mac.gate(1));
    }
    for r in recs.iter_mut().filter(|r| r.really.is_some()) {
        r.stays = true;
    }
    mac.go(1);
    mac.remember(&tests);
    let ran = finish(mac.command("repo", &recs, &tests.args()).spawn().unwrap());
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 1/3 PASS"), "{}", ran.out);
    assert_eq!(mac.of("schedule_decision").len(), 1, "nothing else started");
    let result = mac.result();
    let failed: Vec<&Value> = result.values().filter(|i| i["passed"] == false).collect();
    assert_eq!(failed.len(), 2);
    for item in failed {
        let summary = item["summary"].to_string();
        assert!(summary.contains("not run: "), "{summary}");
        assert!(summary.contains("after SIGKILL"), "{summary}");
    }
    assert!(mac.of("sim_released").is_empty());
    assert!(mac.of("slot_released").is_empty());
}

#[test]
fn a_stop_ends_every_lane_and_leaves_nothing_held() {
    let mut tests = Tests::new(3);
    tests.takes = Duration::from_secs(30);
    let mac = Mac::new(6);
    mac.remember(&tests);
    let child = mac.start(&tests, &[]);
    mac.wait_for("three lanes", |m| m.of("sim_leased").len() == 3);
    mac.wait_for("three parts", |m| m.of("schedule_decision").len() == 3);
    // SAFETY: plain kill(2) to the kr child.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let stopped = Instant::now();
    let ran = finish(child);
    assert_eq!(ran.code, Some(143), "{}{}", ran.out, ran.err);
    assert!(
        stopped.elapsed() < Duration::from_secs(9),
        "{:?}",
        stopped.elapsed()
    );
    assert!(mac.of("item_end").is_empty(), "no class has a verdict");
    let aborted = &mac.of("run_aborted")[0];
    let names = |key: &str| aborted[key].as_array().unwrap().len();
    assert_eq!(names("interrupted") + names("not_started"), 3, "{aborted}");
    assert_eq!(mac.of("sim_released").len(), 3);
    nothing_is_held(&mac);
}

/// No slot, device or place in the queue is held any more, also by a kr that is gone.
fn nothing_is_held(mac: &Mac) {
    let pool = kr_resource::Pool::new(mac.state().join("resources"));
    let sim = kr_resource::Resource::Sim;
    let status = pool.status(sim, mac.sim as u32).unwrap();
    assert!(status.holders.is_empty(), "{:?}", status.holders);
    assert!(status.waiters.is_empty(), "{:?}", status.waiters);
    assert!(pool.aside(sim).unwrap().is_empty());
    let locks = kr_sim::DeviceLocks::new(kr_sim::locks_dir(&mac.state()));
    for n in 1..=DEVICES {
        assert!(locks.is_free(&udid(n)), "{} is held", device(n));
    }
}

/// From the events: never more slots held at once than there are. A slot is noted once it
/// is taken and before it is given back.
fn never_more_slots_than_there_are(mac: &Mac, killed: &[u32]) {
    let mut events = mac.events();
    events.sort_by_key(|e| {
        e["ts"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap()
    });
    let mut slots: BTreeMap<u64, Value> = BTreeMap::new();
    let ended = |run: &Value| {
        let of = |e: &&Value| e["run_id"] == *run && e["type"] == "slot_released";
        events.iter().filter(of).count()
    };
    let taken = |run: &Value| {
        let of = |e: &&Value| e["run_id"] == *run && e["type"] == "slot_acquired";
        events.iter().filter(of).count()
    };
    for e in events.iter().filter(|e| e["fields"]["resource"] == "sim") {
        let slot = e["fields"]["slot"].as_u64();
        if e["type"] == "slot_released" {
            slots.remove(&slot.unwrap());
        } else if e["type"] == "slot_acquired" {
            assert!((1..=mac.sim as u64).contains(&slot.unwrap()), "{e}");
            if let Some(before) = slots.insert(slot.unwrap(), e.clone()) {
                // Whoever was killed did not say that it gave its slot back.
                let run = &before["run_id"];
                let gone = !killed.is_empty() && ended(run) < taken(run);
                assert!(gone, "slot {slot:?} is taken twice: {before} and {e}");
            }
        }
    }
}

/// `kr pool lease` of any device, which runs `script`.
fn lease(mac: &Mac, script: &str) -> Child {
    let recs = Tests::new(1).recordings();
    let args = ["pool", "lease", "--task", "lease", "--", "sh", "-c", script];
    mac.command("repo", &recs, &args).spawn().unwrap()
}

#[test]
fn a_lane_gives_its_simulator_to_whoever_waits_once_its_part_is_done() {
    // Three slots and four devices: two lanes of the run, and one slot for a lease.
    for (sim, held) in [(4, 2), (3, 1)] {
        let mut tests = Tests::of_many_classes(sim_lanes(sim));
        let mac = Mac::new(sim);
        tests.until = vec![mac.gate(1), mac.gate(2)];
        mac.remember(&tests);
        // They hold the rest of the slots until the end.
        let others: Vec<Child> = (0..held).map(|_| lease(&mac, "exec sleep 60")).collect();
        mac.wait_for("the leases", |m| m.of("sim_leased").len() == held);
        let run = mac.start(&tests, &[]);
        mac.wait_for("two lanes", |m| m.of("sim_leased").len() == held + 2);
        for round in 1..=2 {
            let waiter = lease(&mac, "exec true");
            mac.wait_for_waiters(1);
            mac.go(round);
            assert_eq!(finish(waiter).code, Some(0));
            // One waited, so one was given away.
            let released = mac.of("slot_released");
            let yielded = released.iter().filter(|f| f["yielded"] == true).count();
            assert_eq!(yielded, round, "{released:#?}");
            // Then the run gets a second one again.
            let leased = held + 2 * (round + 1);
            if round == 1 {
                mac.wait_for("two lanes again", |m| m.of("sim_leased").len() == leased);
            }
        }
        let ran = finish(run);
        assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
        never_more_slots_than_there_are(&mac, &[]);
        for mut other in others {
            // SAFETY: plain kill(2) to a child of this test.
            unsafe { libc::kill(other.id() as libc::pid_t, libc::SIGTERM) };
            other.wait().unwrap();
        }
        nothing_is_held(&mac);
    }
}

fn sim_lanes(sim: usize) -> usize {
    sim.div_ceil(2)
}

#[test]
fn a_lane_gives_its_simulator_to_whoever_waits_for_one_though_slots_are_free() {
    // Eight slots, but the run has all four devices.
    let mut tests = Tests::of_many_classes(4);
    let mac = Mac::new(8);
    tests.until = vec![mac.gate(1)];
    // Long enough for the other lanes to end their part meanwhile.
    tests.shutdown = Duration::from_millis(400);
    mac.remember(&tests);
    let run = mac.start(&tests, &[]);
    mac.wait_for("four lanes", |m| m.of("sim_leased").len() == 4);
    let waiter = lease(&mac, "exec true");
    mac.wait_for_waiters(1);
    mac.go(1);
    assert_eq!(finish(waiter).code, Some(0));
    let ran = finish(run);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    // One waited, so one was given away, though four lanes ended a part at once.
    let released = mac.of("slot_released");
    let yielded = released.iter().filter(|f| f["yielded"] == true);
    assert_eq!(yielded.count(), 1, "{released:#?}");
    nothing_is_held(&mac);
}

#[test]
fn the_simulator_that_is_given_away_is_shut_down_and_free_while_the_run_goes_on() {
    // Four devices for four lanes, and somebody waits for just the one of lane 3.
    let mut tests = Tests::of_many_classes(4);
    let mac = Mac::new(8);
    // The run is not over before the other one is.
    tests.until = vec![mac.gate(1), mac.gate(2)];
    mac.remember(&tests);
    let run = mac.start(&tests, &[]);
    mac.wait_for("four lanes", |m| m.of("sim_leased").len() == 4);
    let third = mac.of("sim_leased")[2]["device"]
        .as_str()
        .unwrap()
        .to_owned();
    let recs = Tests::new(1).recordings();
    let args = [
        "pool", "lease", "--name", &third, "--task", "lease", "--", "true",
    ];
    let waiter = mac.command("repo", &recs, &args).spawn().unwrap();
    mac.wait_for_waiters(1);
    mac.go(1);
    let waiter = finish(waiter);
    mac.go(2);
    assert_eq!(waiter.code, Some(0), "{}{}", waiter.out, waiter.err);
    let ran = finish(run);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let events = mac.events();
    let at = |what: &str, is: &dyn Fn(&Value) -> bool| {
        let found = events
            .iter()
            .position(|e| e["type"] == what && is(&e["fields"]));
        found.unwrap_or_else(|| panic!("no {what}: {events:#?}"))
    };
    // It is shut down and given back, and whoever waited for it has it before the run is
    // over. (It is free a moment before the events say so.)
    let shut_down = at("sim_released", &|f| f["device"] == *third);
    let given = at("slot_released", &|f| f["yielded"] == true);
    let had = at("sim_leased", &|f| {
        f["task"].as_str().unwrap().starts_with("lease")
    });
    let over = at("run_end", &|_| true);
    assert_eq!(events[had]["fields"]["device"], *third);
    assert!(
        shut_down < given && given < over && had < over,
        "{events:#?}"
    );
    // One waited, so one was given away.
    let released = mac.of("slot_released");
    assert_eq!(released.iter().filter(|f| f["yielded"] == true).count(), 1);
}

#[test]
fn products_that_change_while_several_lanes_run_fail_each_of_their_parts() {
    let mut tests = Tests::new(3);
    let mac = Mac::new(6);
    tests.until = vec![mac.gate(1)];
    mac.remember(&tests);
    // Built elsewhere, with what its tests need and was not recorded.
    let repo = mac.home.path().join("repo");
    let given = repo.join("build/Mine");
    std::fs::rename(repo.join("build/kr/DerivedData/Build/Products"), &given).unwrap();
    let built = given.join("Debug-iphonesimulator");
    std::fs::create_dir_all(built.join("KrSampleUITests-Runner.app")).unwrap();
    std::fs::write(built.join("KrSample.app/KrSample"), "one").unwrap();
    let mut recs = tests.recordings();
    for a in recs.iter_mut().flat_map(|r| &mut r.args) {
        *a = a.replace("build/kr/DerivedData/Build/Products", "build/Mine");
    }
    let file = "build/Mine/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun";
    let args = [&tests.args()[..], &["--xctestrun", file]].concat();
    let child = mac.command("repo", &recs, &args).spawn().unwrap();
    // A part has its directory once kr has seen that the products are the same.
    mac.wait_for("three parts", |_| {
        let runs = std::fs::read_dir(repo.join("build/kr/evidence"))
            .into_iter()
            .flatten();
        let classes = runs.flat_map(|run| std::fs::read_dir(run.unwrap().path()).unwrap());
        let parts = classes.filter_map(|class| std::fs::read_dir(class.unwrap().path()).ok());
        parts.flatten().count() == 3
    });
    std::fs::write(built.join("KrSample.app/KrSample"), "two").unwrap();
    mac.go(1);
    let ran = finish(child);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 0/3 PASS"), "{}", ran.out);
    let ends = mac.of("item_end");
    assert_eq!(ends.len(), 3);
    for end in &ends {
        let changed = end["products_changed"].is_string() || end["not_run"].is_string();
        assert!(changed, "{end:#}");
    }
    let during = ends.iter().filter(|f| f["products_changed"].is_string());
    assert!(during.count() >= 2, "{ends:#?}");
}

#[test]
fn a_run_ends_or_stops_without_the_lanes_it_did_not_get() {
    // Others hold all slots but one until the end.
    let mut tests = Tests::new(2);
    let mac = Mac::new(4);
    mac.remember(&tests);
    let others: Vec<Child> = (0..3).map(|_| lease(&mac, "exec sleep 60")).collect();
    mac.wait_for("the leases", |m| m.of("sim_leased").len() == 3);
    let ran = finish(mac.start(&tests, &[]));
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(mac.of("parts_planned")[0]["lanes"], 2);
    assert_eq!(mac.of("sim_leased").len(), 4, "one lane was enough");
    let slots = mac.of("slot_acquired");
    assert!(
        slots.iter().all(|f| f["extra"] != true),
        "nor for nothing: {slots:#?}"
    );

    tests.takes = Duration::from_secs(20);
    let run = mac.start(&tests, &[]);
    mac.wait_for("its lane", |m| m.of("sim_leased").len() == 5);
    // SAFETY: plain kill(2) to the kr child.
    unsafe { libc::kill(run.id() as libc::pid_t, libc::SIGTERM) };
    let stopped = Instant::now();
    assert_eq!(finish(run).code, Some(143));
    assert!(stopped.elapsed() < Duration::from_secs(5));
    for mut other in others {
        // SAFETY: plain kill(2) to a child of this test.
        unsafe { libc::kill(other.id() as libc::pid_t, libc::SIGTERM) };
        other.wait().unwrap();
    }
    nothing_is_held(&mac);
}

#[test]
fn a_run_on_one_named_device_has_one_lane() {
    let tests = Tests::new(1);
    let mac = Mac::new(8);
    mac.remember(&tests);
    let ran = finish(mac.start(&tests, &["--name", &device(2)]));
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(mac.of("parts_planned")[0]["lanes"], 1);
    let devices: Vec<String> = mac.result().values().flat_map(parts).map(|p| p.0).collect();
    assert!(devices.iter().all(|d| *d == device(2)), "{devices:?}");
}

/// A small generator with a fixed seed (SplitMix64).
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

/// Notes when it had which device, for as long as it had it.
fn noting(mac: &Mac, seconds: f64) -> String {
    let file = mac.home.path().join("leases.txt");
    let now = "/usr/bin/perl -MTime::HiRes=time -e 'printf qq(%d), time*1000'";
    format!(
        "a=$({now}); sleep {seconds}; b=$({now}); echo \"$KR_SIM_NAME $a $b\" >> '{}'",
        file.display()
    )
}

/// Several worktrees run named tests while others lease devices and take plain slots; some
/// are killed, and their commands go on.
fn everybody_wants_simulators(seed: u64) {
    const SIM: usize = 5;
    let mut dice = Dice(seed);
    let mut tests = Tests::new(3);
    tests.takes = Duration::from_millis(120);
    let mac = Mac::new(SIM);
    mac.remember(&tests);
    let repos = ["repo", "second", "third"];
    for repo in &repos[1..] {
        mac.worktree(repo);
    }
    let of_run = tests.recordings();
    let of_lease = Tests::new(1).recordings();
    let mut children: Vec<(&str, Child, bool)> = Vec::new();
    let mut killed = Vec::new();
    for n in 0..18 {
        let repo = repos[n % repos.len()];
        let seconds = 0.2 + dice.below(5) as f64 / 10.0;
        let script = noting(&mac, seconds);
        let sleep = format!("{seconds}");
        let (kind, recs, args): (_, _, Vec<&str>) = match dice.below(3) {
            0 => ("run", &of_run, tests.args()),
            1 => {
                let args = vec![
                    "pool", "lease", "--task", "lease", "--", "sh", "-c", &script,
                ];
                ("lease", &of_lease, args)
            }
            _ => (
                "lock",
                &of_lease,
                vec!["lock", "sim", "--task", "lock", "--", "sleep", &sleep],
            ),
        };
        let mut cmd = mac.command(repo, recs, &args);
        children.push((kind, cmd.spawn().unwrap(), false));
        std::thread::sleep(Duration::from_millis(50 + dice.below(250)));
        if dice.below(3) == 0 {
            let victim = dice.below(children.len() as u64) as usize;
            let (_, child, dead) = &mut children[victim];
            if child.try_wait().unwrap().is_none() {
                // The kr process alone, by its PID.
                child.kill().unwrap();
                *dead = true;
                killed.push(child.id());
            }
        }
    }
    for (kind, child, dead) in children {
        let ran = finish(child);
        assert!(
            dead || ran.code == Some(0),
            "{kind}: {:?} {}{}",
            ran.code,
            ran.out,
            ran.err
        );
    }
    never_more_slots_than_there_are(&mac, &killed);

    // Whoever had a device had it alone, also if its kr was killed: (device, from, to).
    let mut had: Vec<(String, i64, i64)> = Vec::new();
    for end in mac.of("item_end") {
        for (device, (start, end)) in parts(&end) {
            had.push((device, start.as_millisecond(), end.as_millisecond()));
        }
    }
    let leases = std::fs::read_to_string(mac.home.path().join("leases.txt")).unwrap_or_default();
    for line in leases.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let time = |n: usize| words[n].parse::<i64>().unwrap();
        had.push((words[0].to_owned(), time(1), time(2)));
    }
    println!("seed {seed}: {} uses of a device", had.len());
    had.sort();
    for pair in had.windows(2) {
        let (one, other) = (&pair[0], &pair[1]);
        assert!(
            one.0 != other.0 || one.2 <= other.1,
            "at once: {one:?} and {other:?}"
        );
    }

    let slots = mac.of("slot_acquired");
    let extra = slots.iter().filter(|f| f["extra"] == true).count();
    let released = mac.of("slot_released");
    let yielded = released.iter().filter(|f| f["yielded"] == true).count();
    let waited = slots
        .iter()
        .filter(|f| f["waited_ms"].as_u64() > Some(100))
        .count();
    println!(
        "seed {seed}: {} slots taken, {extra} by extra lanes; {waited} waited; {yielded} yielded; {} killed",
        slots.len(),
        killed.len(),
    );

    // The commands of those that were killed have ended: `finish` waits for the end of their
    // output. So nothing is left behind.
    nothing_is_held(&mac);
    let ran = finish(mac.start(&tests, &[]));
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
}

#[test]
fn nobody_gets_too_much_or_is_left_behind_when_some_are_killed() {
    std::thread::scope(|scope| {
        for seed in std::env::var("SEEDS").map_or(vec![1, 2, 3], |s| {
            s.split(',').map(|n| n.parse().unwrap()).collect()
        }) {
            scope.spawn(move || everybody_wants_simulators(seed));
        }
    });
}
