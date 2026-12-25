//! Many tasks on one Mac in virtual time (ADR 0035 §7, `kr simulate --arrivals`): each
//! arrives when it did, and its lanes are driven by the same [`Run`] as a real run's. What
//! is modelled here is only what the lanes share: the `sim` slots and the pool devices, with
//! the rule of the real queue (ADR 0034), simpler than the real one: slots and devices are
//! given back and looked for in no time, nobody asks for one device by its name, and neither
//! the load nor the old machine lock holds anybody up.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::parts::{History, class_of, lanes_up_to, split};
use crate::schedule::{Action, Done, Executor, LaneId, Lanes, Run};

/// What a task does with its simulators.
#[derive(Debug, Clone)]
pub enum Work {
    /// Holds one slot, and a device of `kind` if it needs one, for this long, whatever it
    /// does there.
    Hold(Duration),
    /// Runs these tests, by the rules of `kr run --only`.
    Tests(Vec<Test>),
}

#[derive(Debug, Clone)]
pub struct Test {
    /// "Target/Class/method()".
    pub id: String,
    pub took: Duration,
    pub passed: bool,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub arrival: Duration,
    /// The pool it takes its device from; `None` for a slot alone.
    pub kind: Option<String>,
    pub work: Work,
}

/// What everything around the tests takes.
#[derive(Debug, Clone, Copy)]
pub struct Costs {
    pub boot: Duration,
    /// Listing the tests.
    pub list: Duration,
    /// One `test-without-building` call, besides its tests.
    pub call: Duration,
    /// What the first call on a device that just booted takes longer.
    pub first_call: Duration,
}

/// How a Mac is set up, and what a run of named tests may use of it.
#[derive(Debug, Clone)]
pub struct Setting {
    pub capacity: usize,
    /// Devices per pool.
    pub devices: BTreeMap<String, usize>,
    pub costs: Costs,
    /// Simulators one run of named tests may use at once.
    pub cap: usize,
    /// How much longer tests take for each simulator that is busy beyond the third.
    pub slowdown: f64,
}

/// How a task went.
#[derive(Debug, Clone, Default)]
pub struct Went {
    pub arrival: Duration,
    /// When it got its first simulator.
    pub started: Duration,
    pub ended: Duration,
    /// Simulator time over all its lanes.
    pub held: Duration,
    pub extra_lanes: usize,
    pub yields: usize,
}

/// Replays `tasks`, in the order they arrive.
pub fn replay(tasks: &[Task], setting: &Setting) -> Vec<Went> {
    let mut mac = Mac {
        setting,
        tasks,
        now: Duration::ZERO,
        slots: setting.capacity,
        devices: setting.devices.clone(),
        waiting: Vec::new(),
        looking: Vec::new(),
        holding: BTreeMap::new(),
        pending: Vec::new(),
        seq: 0,
        history: BTreeMap::new(),
        went: tasks
            .iter()
            .map(|t| Went {
                arrival: t.arrival,
                ..Went::default()
            })
            .collect(),
    };
    let mut runs: Vec<Option<Run<Item, ()>>> = tasks.iter().map(|_| None).collect();
    let mut next = 0;
    loop {
        let due = mac.pending.iter().map(|p| (p.at, p.seq)).min();
        let arrival = tasks.get(next).map(|t| t.arrival);
        let (task, event) = match (arrival, due) {
            (Some(at), due) if due.is_none_or(|(first, _)| at <= first) => {
                mac.now = mac.now.max(at);
                next += 1;
                (next - 1, None)
            }
            (_, Some(due)) => {
                let is = |p: &Pending| (p.at, p.seq) == due;
                let i = mac.pending.iter().position(is).expect("it is the first");
                let p = mac.pending.swap_remove(i);
                mac.now = p.at;
                (p.task, Some(p.event))
            }
            (_, None) => break,
        };
        let now = mac.now;
        let mut of_task = OfTask {
            mac: &mut mac,
            task,
        };
        let run = runs[task].get_or_insert_with(|| {
            let kind = tasks[task].kind.clone().unwrap_or_default();
            Run::new(Lanes {
                order: vec![kind.clone()],
                queues: BTreeMap::from([(kind, [Item::All].into())]),
            })
        });
        match event {
            None => run.start(&mut of_task, now),
            Some(event) => run.handle(event, &mut of_task, now),
        }
        if run.is_over() {
            mac.went[task].ended = now;
            mac.remember(task);
        }
        mac.hand_out();
    }
    mac.went
}

#[derive(Debug, Clone)]
enum Item {
    /// All of a task: its hold, or the listing of its tests.
    All,
    Part(Vec<Test>),
}

struct Pending {
    at: Duration,
    seq: u64,
    task: usize,
    event: Done<Item, ()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Lane {
    task: usize,
    lane: LaneId,
}

struct Mac<'a> {
    setting: &'a Setting,
    tasks: &'a [Task],
    now: Duration,
    /// Free ones.
    slots: usize,
    devices: BTreeMap<String, usize>,
    /// In the order they queued.
    waiting: Vec<Lane>,
    looking: Vec<Lane>,
    /// Since when, and whether tests ran there already.
    holding: BTreeMap<Lane, (Duration, bool)>,
    pending: Vec<Pending>,
    seq: u64,
    /// Per pool, from the tasks that have ended.
    history: BTreeMap<String, History>,
    went: Vec<Went>,
}

impl Mac<'_> {
    fn at(&mut self, after: Duration, task: usize, event: Done<Item, ()>) {
        self.seq += 1;
        self.pending.push(Pending {
            at: self.now + after,
            seq: self.seq,
            task,
            event,
        });
    }

    fn kind(&self, task: usize) -> Option<&String> {
        self.tasks[task].kind.as_ref()
    }

    fn has_device(&self, task: usize) -> bool {
        let free = |kind| self.devices.get(kind).is_some_and(|n| *n > 0);
        self.kind(task).is_none_or(free)
    }

    /// Gives what is free to whoever waits, in order; one without a device to be had holds
    /// nobody up. What is left after that nobody waits for, so it goes to the lanes that
    /// look for it.
    fn hand_out(&mut self) {
        let mut i = 0;
        while i < self.waiting.len() && self.slots > 0 {
            let lane = self.waiting[i];
            if self.has_device(lane.task) {
                self.waiting.remove(i);
                self.give(lane);
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.looking.len() && self.slots > 0 {
            let lane = self.looking[i];
            if self.has_device(lane.task) {
                self.looking.remove(i);
                self.went[lane.task].extra_lanes += 1;
                self.give(lane);
            } else {
                i += 1;
            }
        }
    }

    fn give(&mut self, lane: Lane) {
        self.slots -= 1;
        if let Some(kind) = self.kind(lane.task).cloned() {
            *self.devices.get_mut(&kind).expect("it is free") -= 1;
        }
        if lane.lane == 0 {
            self.went[lane.task].started = self.now;
        }
        self.holding.insert(lane, (self.now, false));
        self.at(Duration::ZERO, lane.task, Done::Taken(lane.lane));
    }

    fn take_back(&mut self, lane: Lane) {
        let (since, _) = self.holding.remove(&lane).expect("it holds a device");
        self.went[lane.task].held += self.now - since;
        self.slots += 1;
        if let Some(kind) = self.kind(lane.task).cloned() {
            *self.devices.entry(kind).or_default() += 1;
        }
        self.at(Duration::ZERO, lane.task, Done::Released(lane.lane));
    }

    fn remember(&mut self, task: usize) {
        if let (Some(kind), Work::Tests(tests)) = (&self.tasks[task].kind, &self.tasks[task].work) {
            let history = self.history.entry(kind.clone()).or_default();
            for t in tests.iter().filter(|t| t.passed) {
                history.passed(&t.id, t.took);
            }
        }
    }

    /// The parts of a task's tests and how many lanes may run them, as `kr run --only`
    /// plans them with what is known by now.
    fn plan(&self, task: usize, tests: &[Test]) -> (Vec<Item>, usize) {
        let none = History::default();
        let kind = self.kind(task).cloned().unwrap_or_default();
        let history = self.history.get(&kind).unwrap_or(&none);
        let mut classes: Vec<(&str, Vec<(Test, Duration)>)> = Vec::new();
        for t in tests {
            let estimated = (t.clone(), history.estimate(&t.id));
            match classes.iter_mut().find(|c| c.0 == class_of(&t.id)) {
                Some((_, tests)) => tests.push(estimated),
                None => classes.push((class_of(&t.id), vec![estimated])),
            }
        }
        let total = classes.iter().flat_map(|c| &c.1).map(|t| t.1).sum();
        let devices = self.setting.devices.get(&kind).copied().unwrap_or(1);
        let lanes = lanes_up_to(self.setting.cap, devices, total);
        let parts = split(classes.into_iter().map(|c| c.1).collect(), lanes);
        let items = parts.into_iter().map(|p| Item::Part(p.tests));
        (items.collect(), lanes)
    }
}

/// The lanes of one task, as [`Run`] sees them.
struct OfTask<'m, 'a> {
    mac: &'m mut Mac<'a>,
    task: usize,
}

impl Executor for OfTask<'_, '_> {
    type Item = Item;
    type Output = ();

    fn start(&mut self, action: Action<Item>) {
        let task = self.task;
        let costs = self.mac.setting.costs;
        let work = &self.mac.tasks[task].work;
        match action {
            Action::Take(lane) => self.mac.waiting.push(Lane { task, lane }),
            Action::TakeSpare(lane) => self.mac.looking.push(Lane { task, lane }),
            Action::Lease(lane) => {
                let boot = match work {
                    Work::Hold(_) => Duration::ZERO, // it is part of the hold
                    Work::Tests(_) => costs.boot,
                };
                self.mac.at(boot, task, Done::Leased(lane));
            }
            Action::Run(lane, item) => {
                let busy = self.mac.holding.len();
                let holding = self.mac.holding.get_mut(&Lane { task, lane });
                let (_, warm) = holding.expect("a lane runs on a device");
                let first = match std::mem::replace(warm, true) {
                    true => Duration::ZERO,
                    false => costs.first_call,
                };
                match (item, work) {
                    (Item::Part(tests), _) => {
                        let own: Duration = tests.iter().map(|t| t.took).sum();
                        let slower =
                            1.0 + self.mac.setting.slowdown * busy.saturating_sub(3) as f64;
                        let took = first + costs.call + own.mul_f64(slower);
                        self.mac.at(took, task, Done::Ran(lane, None));
                    }
                    (Item::All, Work::Hold(hold)) => {
                        self.mac.at(*hold, task, Done::Ran(lane, None));
                    }
                    (Item::All, Work::Tests(tests)) => {
                        let (items, lanes) = self.mac.plan(task, tests);
                        let found = Done::Found { lane, items, lanes };
                        self.mac.at(first + costs.list, task, found);
                    }
                }
            }
            Action::Yield(lane) => {
                self.mac.went[task].yields += 1;
                self.mac.take_back(Lane { task, lane });
            }
            Action::Release(lane, _) | Action::GiveBack(lane) => {
                self.mac.take_back(Lane { task, lane });
            }
        }
    }

    fn wait(&mut self) -> Done<Item, ()> {
        unreachable!("the ends of all tasks come from one place")
    }

    fn stopped(&self) -> bool {
        false
    }

    fn unneeded(&mut self, lane: LaneId) {
        let this = Lane {
            task: self.task,
            lane,
        };
        if let Some(i) = self.mac.looking.iter().position(|l| *l == this) {
            self.mac.looking.remove(i);
            self.mac.at(Duration::ZERO, self.task, Done::GaveUp(lane));
        }
    }

    fn wanted(&mut self, _: LaneId) -> bool {
        let mac = &self.mac;
        let same = |w: &Lane| mac.kind(w.task) == mac.kind(self.task);
        match mac.slots {
            0 => !mac.waiting.is_empty(),
            // With slots to be had, they wait for a device.
            _ => mac.waiting.iter().any(same),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn setting(capacity: usize, devices: usize) -> Setting {
        Setting {
            capacity,
            devices: BTreeMap::from([("iPhone".to_owned(), devices)]),
            costs: Costs {
                boot: secs(2),
                list: secs(5),
                call: secs(7),
                first_call: secs(9),
            },
            cap: capacity.div_ceil(2),
            slowdown: 0.0,
        }
    }

    fn hold(arrival: u64, kind: Option<&str>, seconds: u64) -> Task {
        Task {
            arrival: secs(arrival),
            kind: kind.map(str::to_owned),
            work: Work::Hold(secs(seconds)),
        }
    }

    /// `count` tests of a minute each, all of one class.
    fn tests(arrival: u64, count: usize) -> Task {
        classes(arrival, count, count)
    }

    /// `count` tests of a minute each, `each` in a class.
    fn classes(arrival: u64, count: usize, each: usize) -> Task {
        let test = |n: usize| Test {
            id: format!("UITests/Search{}/test{n}()", n / each),
            took: secs(60),
            passed: true,
        };
        Task {
            arrival: secs(arrival),
            kind: Some("iPhone".to_owned()),
            work: Work::Tests((0..count).map(test).collect()),
        }
    }

    fn times(went: &[Went]) -> Vec<(u64, u64)> {
        let seconds = |w: &Went| (w.started.as_secs(), w.ended.as_secs());
        went.iter().map(seconds).collect()
    }

    #[test]
    fn tasks_take_slots_in_turn_and_one_without_a_device_holds_nobody_up() {
        let phone = Some("iPhone");
        let tasks = [
            hold(0, phone, 100),
            hold(1, phone, 10),
            hold(2, None, 10),
            hold(3, None, 10),
        ];
        // Two slots, one iPhone: the second waits for it, those after it do not wait for the
        // second.
        let went = replay(&tasks, &setting(2, 1));
        assert_eq!(times(&went), [(0, 100), (100, 110), (2, 12), (12, 22)]);
    }

    #[test]
    fn a_run_alone_spreads_over_the_lanes_it_may_use() {
        // Boot 2, first call 9, list 5; then by the unknown 30 s a test, 8 tests are worth
        // four lanes and split in four parts of two.
        let went = replay(&[tests(0, 8)], &setting(8, 6));
        // The extra lanes start at 16: boot 2, first call 9, call 7, two tests.
        assert_eq!(times(&went), [(0, 16 + 2 + 9 + 7 + 120)]);
        assert_eq!((went[0].extra_lanes, went[0].yields), (3, 0));

        let mut one = setting(8, 6);
        one.cap = 1;
        let went = replay(&[tests(0, 8)], &one);
        assert_eq!(times(&went), [(0, 16 + 7 + 480)]);
        assert_eq!(went[0].held, went[0].ended);
    }

    #[test]
    fn a_run_gives_a_device_to_whoever_waits_after_a_part() {
        // It has all four iPhones when somebody comes at 30; the first part ends at
        // 16 + 7 + 120, and there is more to do.
        let mut six = setting(8, 4);
        let tasks = [classes(0, 40, 2), hold(30, Some("iPhone"), 50)];
        let went = replay(&tasks, &six);
        assert!(went[0].yields >= 1, "{went:?}");
        let ended = went[0].ended;
        assert!(
            went[1].started > secs(30) && went[1].started < ended,
            "{went:?}"
        );

        // Slowed down, everything takes longer.
        six.slowdown = 0.05;
        assert!(replay(&tasks, &six)[0].ended > ended);
    }

    #[test]
    fn a_free_slot_goes_to_whoever_queues_before_a_lane_that_looks() {
        // Two slots, both taken: the run has one lane and looks for more. At 50 a slot is
        // free, and somebody has queued since 20.
        let mut two = setting(2, 6);
        two.cap = 2;
        let tasks = [hold(0, None, 50), classes(0, 8, 2), hold(20, None, 30)];
        let went = replay(&tasks, &two);
        assert_eq!((went[2].started, went[2].ended), (secs(50), secs(80)));
        // Then nobody waits any more.
        assert_eq!(went[1].extra_lanes, 1);
    }

    #[test]
    fn a_later_run_is_split_by_what_the_earlier_one_took() {
        let setting = setting(8, 6);
        // Known to take a minute, two tests are worth two lanes; unknown, one.
        let went = replay(&[tests(0, 2), tests(1000, 2)], &setting);
        assert_eq!((went[0].extra_lanes, went[1].extra_lanes), (0, 1));
    }
}
