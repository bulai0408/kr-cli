//! The simulator phase of `kr run`: lanes, their work queues and the `sim` slots
//! (ADR 0005, 0010). A real run and `kr simulate` drive the same code; only the
//! [`Executor`] (what taking a slot, leasing a device and running an item do) and the
//! [`Clock`] differ.
//!
//! Each lane is one leased simulator of a device kind. Lanes queue for a `sim` slot one
//! after another in a fixed order, iPad lanes first; a lane with a slot boots its
//! device, takes items from its kind's queue (shared with the other lanes of the kind)
//! until the queue is empty, then gives the device and the slot back.
//!
//! A run whose work can be spread wider ([`Done::Found`]) also gets extra lanes (ADR 0035
//! §3). They never queue: one looks for a slot and a device that nobody else wants, and
//! holds nothing until it has both. After each item a lane gives its device back if
//! somebody waits for it, as long as another lane of the run goes on.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Index of a lane in [`Lanes::order`].
pub type LaneId = usize;

/// The lanes of a run: the device kind of each lane in the order they queue for a slot,
/// and the work queue of each kind.
#[derive(Debug, Clone)]
pub struct Lanes<I> {
    pub order: Vec<String>,
    pub queues: BTreeMap<String, VecDeque<I>>,
}

/// In which order the lanes of different kinds queue for their slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// iPad kinds first, then the others by name: what `kr run` does. Krill's iPad
    /// items are the longest; starting them first shortens the gate (ADR 0010).
    IpadFirst,
    /// By kind name only: what `kr run` did before (as far as thread timing allowed).
    Name,
}

/// One queue per device kind, keeping the order of `items` (longest first, see
/// [`crate::longest_first`]).
pub fn queues<I>(items: Vec<I>, kind: impl Fn(&I) -> String) -> BTreeMap<String, VecDeque<I>> {
    let mut queues: BTreeMap<String, VecDeque<I>> = BTreeMap::new();
    for item in items {
        queues.entry(kind(&item)).or_default().push_back(item);
    }
    queues
}

/// The lanes for `queues`: per kind, as many as there are slots, devices and items
/// (at least one). `devices` counts the usable devices of each kind; `ipad` tells
/// whether a kind is an iPad.
pub fn lanes<I>(
    queues: BTreeMap<String, VecDeque<I>>,
    devices: &BTreeMap<String, usize>,
    capacity: usize,
    order: Order,
    ipad: impl Fn(&str) -> bool,
) -> Lanes<I> {
    let mut kinds: Vec<&String> = queues.keys().collect();
    if order == Order::IpadFirst {
        kinds.sort_by_key(|kind| !ipad(kind));
    }
    let mut lanes = Vec::new();
    for kind in kinds {
        let count = capacity
            .min(devices.get(kind).copied().unwrap_or(0))
            .min(queues[kind].len())
            .max(1);
        lanes.extend(std::iter::repeat_n(kind.clone(), count));
    }
    Lanes {
        order: lanes,
        queues,
    }
}

/// What the scheduler asks the executor to do. Each action ends with one [`Done`].
#[derive(Debug)]
pub enum Action<I> {
    /// Queue for a `sim` slot, and where devices are shared with others, for a device of
    /// the lane's kind with it (ADR 0034).
    Take(LaneId),
    /// Look for a `sim` slot and a device that are free and that nobody waits for, again and
    /// again until there are, holding nothing meanwhile.
    TakeSpare(LaneId),
    /// Boot a device of the lane's kind (the lane holds a slot).
    Lease(LaneId),
    /// Run an item on the lane's device.
    Run(LaneId, I),
    /// Shut the device down and give it and the slot back; `ok` is false after an error.
    Release(LaneId, bool),
    /// The same as a release without an error, but because somebody else waits.
    Yield(LaneId),
    /// Give the slot back without having booted a device: nothing was left to do.
    GiveBack(LaneId),
}

/// How an action ended.
#[derive(Debug)]
pub enum Done<I, O> {
    Taken(LaneId),
    /// Not an end: the lane's `Take` goes on, but it waits for a device now and not for a
    /// slot, so the next lane may queue.
    SteppedAside(LaneId),
    /// `Take` or `TakeSpare` ended with nothing, after [`Executor::unneeded`].
    GaveUp(LaneId),
    Leased(LaneId),
    /// An item ran; `None` when it has no result (yet): a stop signal ended it midway,
    /// or it is a part of something whose other parts are not done.
    Ran(LaneId, Option<O>),
    /// What ran was not work itself but found some: these items join the lane's queue, in
    /// this order, before anything else in it. The run may use up to `lanes` lanes for them,
    /// this one included.
    Found {
        lane: LaneId,
        items: Vec<I>,
        lanes: usize,
    },
    Released(LaneId),
    /// The action failed. A lane that fails while taking a slot or leasing holds
    /// nothing afterwards; one that fails running an item still holds its device.
    Failed(LaneId, anyhow::Error),
}

pub trait Executor {
    type Item: Clone;
    type Output;
    /// Starts an action; it must not wait for it to end.
    fn start(&mut self, action: Action<Self::Item>);
    /// Waits for the next action to end.
    fn wait(&mut self) -> Done<Self::Item, Self::Output>;
    /// True after a stop signal: no new item starts.
    fn stopped(&self) -> bool;
    /// The scheduler is about to run `item` on `lane`; `queue` is its kind's queue before
    /// the pick, `item` first. For the record only (ADR 0010).
    fn chose(&mut self, _lane: LaneId, _queue: &VecDeque<Self::Item>) {}
    /// Nothing is left for `lane`, which still queues. Its `Take` may end with
    /// [`Done::GaveUp`] now, or as before. May be called again until it ends.
    fn unneeded(&mut self, _lane: LaneId) {}
    /// Why nothing more can run on `lane`'s device, if so: something of what just ran there
    /// could not be ended (ADR 0036). Asked after each item.
    fn check(&self, _lane: LaneId) -> anyhow::Result<()> {
        Ok(())
    }
    /// Whether somebody else waits for what `lane` holds.
    fn wanted(&mut self, _lane: LaneId) -> bool {
        false
    }
}

pub trait Clock {
    /// Time since the start of the run.
    fn now(&self) -> Duration;
}

/// Real time.
pub struct WallClock(Instant);

impl WallClock {
    pub fn start() -> Self {
        Self(Instant::now())
    }
}

impl Clock for WallClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// Time that [`Virtual`] moves forward. Clones share the time.
#[derive(Debug, Clone, Default)]
pub struct VirtualClock(Rc<Cell<Duration>>);

impl Clock for VirtualClock {
    fn now(&self) -> Duration {
        self.0.get()
    }
}

/// When each lane queued, got its slot and ended, and when each item ran.
#[derive(Debug, Clone, Default)]
pub struct Timeline {
    pub lanes: Vec<LaneSpan>,
    pub items: Vec<ItemSpan>,
}

#[derive(Debug, Clone)]
pub struct LaneSpan {
    pub kind: String,
    /// `None` for a lane that never queued (its kind's queue was empty by its turn).
    pub requested: Option<Duration>,
    pub granted: Option<Duration>,
    pub ended: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct ItemSpan {
    pub lane: LaneId,
    pub start: Duration,
    pub end: Duration,
}

impl Timeline {
    /// From the first item's start to the last item's end: the time simulators were in
    /// use, the same measure as in recorded runs.
    pub fn makespan(&self) -> Option<Duration> {
        let start = self.items.iter().map(|i| i.start).min()?;
        let end = self.items.iter().map(|i| i.end).max()?;
        Some(end - start)
    }

    /// Time lanes waited for a slot, as a share of the time from queueing to the end
    /// of each lane that got one.
    pub fn queue_share(&self) -> f64 {
        let (mut waited, mut total) = (Duration::ZERO, Duration::ZERO);
        for lane in &self.lanes {
            if let (Some(r), Some(g), Some(e)) = (lane.requested, lane.granted, lane.ended) {
                waited += g - r;
                total += e - r;
            }
        }
        if total.is_zero() {
            0.0
        } else {
            waited.as_secs_f64() / total.as_secs_f64()
        }
    }
}

/// How the simulator phase ended.
#[derive(Debug)]
pub struct Outcome<I, O> {
    /// Results of the items that ran, in the order they ended.
    pub done: Vec<O>,
    /// Items no lane took, per kind in lane order: after a stop signal, or when every
    /// lane of the kind failed.
    pub left: Vec<(String, Vec<I>)>,
    /// Lane errors with the lane's kind, in the order they happened.
    pub errors: Vec<(String, anyhow::Error)>,
    pub timeline: Timeline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// For a slot.
    Waiting,
    /// For a device; the next lane has queued.
    Aside,
    /// An extra lane: for a slot and a device nobody else wants.
    Looking,
    Leasing,
    Running(Duration),
    Releasing,
    Over,
}

/// Runs the lanes to the end. An item's error is the executor's to turn into a result;
/// a lane that fails ends, and the other lanes of its kind take over its queue.
pub fn drive<E: Executor>(
    lanes: Lanes<E::Item>,
    exec: &mut E,
    clock: &dyn Clock,
) -> Outcome<E::Item, E::Output> {
    let mut run = Run::new(lanes);
    run.start(exec, clock.now());
    while !run.is_over() {
        let event = exec.wait();
        run.handle(event, exec, clock.now());
    }
    run.finish()
}

/// The lanes of one run, one step at a time: [`drive`] for whoever has the ends of the
/// actions of several runs to hand out.
pub struct Run<I, O> {
    order: Vec<String>,
    queues: BTreeMap<String, VecDeque<I>>,
    state: Vec<State>,
    timeline: Timeline,
    /// The next lane to queue for a slot.
    next: LaneId,
    /// Lanes that have not ended.
    in_flight: usize,
    /// Slots the run may have at once.
    most: usize,
    /// Slots the run has: taken and not given back, whatever their lanes do.
    slots: usize,
    /// Set after a lane failed: what failed on one device may fail on the next one too, so
    /// no more lanes are added.
    failed: bool,
    /// Lanes that gave their device back to somebody who waited, less those queued for again.
    owed: usize,
    done: Vec<O>,
    errors: Vec<(String, anyhow::Error)>,
}

impl<I: Clone, O> Run<I, O> {
    pub fn new(lanes: Lanes<I>) -> Self {
        let span = |kind: &String| LaneSpan {
            kind: kind.clone(),
            requested: None,
            granted: None,
            ended: None,
        };
        Self {
            timeline: Timeline {
                lanes: lanes.order.iter().map(span).collect(),
                items: Vec::new(),
            },
            state: vec![State::Over; lanes.order.len()],
            order: lanes.order,
            queues: lanes.queues,
            next: 0,
            in_flight: 0,
            most: 0,
            slots: 0,
            failed: false,
            owed: 0,
            done: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Starts the first actions, at `now`.
    pub fn start(&mut self, exec: &mut impl Executor<Item = I, Output = O>, now: Duration) {
        self.queue_next(exec, now);
    }

    /// True once every action has ended and none follows.
    pub fn is_over(&self) -> bool {
        self.in_flight == 0
    }

    /// Takes the end of an action, at `now`, and starts what follows from it.
    pub fn handle(
        &mut self,
        event: Done<I, O>,
        exec: &mut impl Executor<Item = I, Output = O>,
        now: Duration,
    ) {
        self.step(event, exec, now);
        self.spread(exec, now);
    }

    fn step(
        &mut self,
        event: Done<I, O>,
        exec: &mut impl Executor<Item = I, Output = O>,
        now: Duration,
    ) {
        match event {
            Done::Taken(lane) => {
                self.slots += 1;
                self.timeline.lanes[lane].granted = Some(now);
                let was_next = self.state[lane] == State::Waiting;
                // What it looked for may be what just failed another lane.
                let too_late = self.state[lane] == State::Looking && self.failed;
                // Other lanes may have finished the work while this one waited.
                if !self.has_work(lane) || exec.stopped() || too_late {
                    self.state[lane] = State::Releasing;
                    exec.start(Action::GiveBack(lane));
                } else {
                    self.state[lane] = State::Leasing;
                    exec.start(Action::Lease(lane));
                }
                if was_next {
                    self.queue_next(exec, now);
                }
            }
            Done::SteppedAside(lane) => {
                if self.state[lane] == State::Waiting {
                    self.state[lane] = State::Aside;
                    self.queue_next(exec, now);
                }
            }
            Done::GaveUp(lane) => self.stop_queueing(lane, exec, now),
            Done::Leased(lane) => self.next_item(lane, exec, now),
            Done::Ran(lane, output) => {
                if let State::Running(start) = self.state[lane] {
                    self.timeline.items.push(ItemSpan {
                        lane,
                        start,
                        end: now,
                    });
                }
                self.done.extend(output);
                if let Err(error) = exec.check(lane) {
                    self.fail(lane, error, exec, now);
                } else if self.goes_on_without(lane) && !exec.stopped() && exec.wanted(lane) {
                    self.owed += 1;
                    self.state[lane] = State::Releasing;
                    exec.start(Action::Yield(lane));
                } else {
                    self.next_item(lane, exec, now);
                }
            }
            Done::Found { lane, items, lanes } => {
                self.most = lanes;
                let queue = self.queues.entry(self.order[lane].clone()).or_default();
                for item in items.into_iter().rev() {
                    queue.push_front(item);
                }
                match exec.check(lane) {
                    Ok(()) => self.next_item(lane, exec, now),
                    Err(error) => self.fail(lane, error, exec, now),
                }
            }
            Done::Released(lane) => self.end(lane, now),
            Done::Failed(lane, error) => self.fail(lane, error, exec, now),
        }
    }

    /// Ends a lane after an error; the other lanes of its kind do what is left.
    fn fail(
        &mut self,
        lane: LaneId,
        error: anyhow::Error,
        exec: &mut impl Executor<Item = I, Output = O>,
        now: Duration,
    ) {
        self.failed = true;
        self.errors.push((self.order[lane].clone(), error));
        match self.state[lane] {
            // It still holds its device.
            State::Running(_) => {
                self.state[lane] = State::Releasing;
                exec.start(Action::Release(lane, false));
            }
            State::Waiting | State::Aside | State::Looking => {
                self.stop_queueing(lane, exec, now);
            }
            State::Leasing | State::Releasing | State::Over => self.end(lane, now),
        }
    }

    /// How the run ended, once it [is over](Self::is_over).
    pub fn finish(mut self) -> Outcome<I, O> {
        let mut left = Vec::new();
        for kind in &self.order {
            if let Some(queue) = self.queues.remove(kind)
                && !queue.is_empty()
            {
                left.push((kind.clone(), queue.into()));
            }
        }
        Outcome {
            done: self.done,
            left,
            errors: self.errors,
            timeline: self.timeline,
        }
    }

    /// Queues the next lane that has work for a slot. One lane queues at a time, so
    /// the slots go to the lanes in order.
    fn queue_next(&mut self, exec: &mut impl Executor<Item = I, Output = O>, now: Duration) {
        while self.next < self.order.len() {
            let lane = self.next;
            self.next += 1;
            if !self.has_work(lane) || exec.stopped() {
                continue;
            }
            self.timeline.lanes[lane].requested = Some(now);
            self.state[lane] = State::Waiting;
            self.in_flight += 1;
            exec.start(Action::Take(lane));
            return;
        }
    }

    /// Adds a lane if the run may have more and there is work for it, and sees to it that
    /// what is left does not depend on extra lanes alone.
    fn spread(&mut self, exec: &mut impl Executor<Item = I, Output = O>, now: Duration) {
        let has = |of: fn(&State) -> bool| self.state.iter().any(of);
        let going = has(|s| matches!(s, State::Leasing | State::Running(_)));
        let queues = has(|s| matches!(s, State::Waiting | State::Aside));
        let looks = self.state.iter().position(|s| *s == State::Looking);
        let leasing = self.state.iter().filter(|s| **s == State::Leasing);
        // Those that boot take one item each. Extra lanes are for the kind of the lane that
        // found the work.
        let work = self.order.first().and_then(|kind| self.queues.get(kind));
        let work = work.map_or(0, VecDeque::len) > leasing.count() && !exec.stopped();
        if work && !going && !queues && self.owed > 0 && self.has_room() {
            // Whoever waited has had its turn: queue again, as at the start.
            self.owed -= 1;
            let lane = self.add_lane(State::Waiting);
            self.timeline.lanes[lane].requested = Some(now);
            exec.start(Action::Take(lane));
        } else if let Some(lane) = looks {
            if !work || !going || self.failed {
                exec.unneeded(lane);
            }
        } else if work && going && !self.failed && self.has_room() {
            let lane = self.add_lane(State::Looking);
            exec.start(Action::TakeSpare(lane));
        }
    }

    /// Whether one more lane may ask for a slot: with it and with all that may get one before
    /// it, the run has no more slots than it may use. A slot counts until it is given back.
    fn has_room(&self) -> bool {
        let asks = |s: &&State| matches!(s, State::Waiting | State::Aside | State::Looking);
        self.slots + self.state.iter().filter(asks).count() < self.most
    }

    fn add_lane(&mut self, state: State) -> LaneId {
        let kind = self.order[0].clone();
        self.timeline.lanes.push(LaneSpan {
            kind: kind.clone(),
            requested: None,
            granted: None,
            ended: None,
        });
        self.order.push(kind);
        self.next = self.order.len();
        self.state.push(state);
        self.in_flight += 1;
        self.order.len() - 1
    }

    /// Whether there is more to do than `lane` just did, and another lane that is doing it.
    fn goes_on_without(&self, lane: LaneId) -> bool {
        let running =
            |other: &LaneId| *other != lane && matches!(self.state[*other], State::Running(_));
        self.most > 1 && self.has_work(lane) && (0..self.state.len()).any(|l| running(&l))
    }

    fn has_work(&self, lane: LaneId) -> bool {
        self.queues
            .get(&self.order[lane])
            .is_some_and(|q| !q.is_empty())
    }

    /// Starts the lane's next item; releases the lane when there is none or after a
    /// stop signal.
    fn next_item(
        &mut self,
        lane: LaneId,
        exec: &mut impl Executor<Item = I, Output = O>,
        now: Duration,
    ) {
        let item = if exec.stopped() {
            None
        } else {
            let queue = self.queues.get_mut(&self.order[lane]);
            if let Some(queue) = &queue
                && !queue.is_empty()
            {
                exec.chose(lane, queue);
            }
            queue.and_then(VecDeque::pop_front)
        };
        if !self.has_work(lane) {
            for other in 0..self.order.len() {
                if self.order[other] == self.order[lane]
                    && matches!(
                        self.state[other],
                        State::Waiting | State::Aside | State::Looking
                    )
                {
                    exec.unneeded(other);
                }
            }
        }
        match item {
            Some(item) => {
                self.state[lane] = State::Running(now);
                exec.start(Action::Run(lane, item));
            }
            None => {
                self.state[lane] = State::Releasing;
                exec.start(Action::Release(lane, true));
            }
        }
    }

    /// Ends a lane that got nothing.
    fn stop_queueing(
        &mut self,
        lane: LaneId,
        exec: &mut impl Executor<Item = I, Output = O>,
        now: Duration,
    ) {
        let was_next = self.state[lane] == State::Waiting;
        self.state[lane] = State::Over;
        self.in_flight -= 1;
        if was_next {
            self.queue_next(exec, now);
        }
    }

    /// Ends a lane that has given its slot back.
    fn end(&mut self, lane: LaneId, now: Duration) {
        self.slots -= 1;
        self.timeline.lanes[lane].ended = Some(now);
        self.state[lane] = State::Over;
        self.in_flight -= 1;
    }
}

/// An executor in virtual time for `kr simulate` and `kr plan`: `capacity` slots taken
/// first come first served, a boot per lease, and each item taking `duration`.
pub struct Virtual<I> {
    clock: VirtualClock,
    free: usize,
    waiting: VecDeque<LaneId>,
    /// Lanes that look for a spare slot.
    looking: Vec<LaneId>,
    boot: Duration,
    duration: Box<dyn Fn(&I) -> Duration>,
    /// (time, sequence, event): the earliest first, ties in the order they came.
    pending: Vec<(Duration, u64, Done<I, I>)>,
    seq: u64,
}

impl<I> Virtual<I> {
    pub fn new(
        clock: VirtualClock,
        capacity: usize,
        boot: Duration,
        duration: impl Fn(&I) -> Duration + 'static,
    ) -> Self {
        Self {
            clock,
            free: capacity,
            waiting: VecDeque::new(),
            looking: Vec::new(),
            boot,
            duration: Box::new(duration),
            pending: Vec::new(),
            seq: 0,
        }
    }

    fn at(&mut self, after: Duration, event: Done<I, I>) {
        self.seq += 1;
        self.pending
            .push((self.clock.now() + after, self.seq, event));
    }

    fn free_slot(&mut self) {
        match self.waiting.pop_front() {
            Some(lane) => self.at(Duration::ZERO, Done::Taken(lane)),
            None => match self.looking.pop() {
                Some(lane) => self.at(Duration::ZERO, Done::Taken(lane)),
                None => self.free += 1,
            },
        }
    }
}

impl<I: Clone> Executor for Virtual<I> {
    type Item = I;
    type Output = I;

    fn start(&mut self, action: Action<I>) {
        match action {
            Action::Take(lane) => {
                if self.free > 0 {
                    self.free -= 1;
                    self.at(Duration::ZERO, Done::Taken(lane));
                } else {
                    self.waiting.push_back(lane);
                }
            }
            Action::TakeSpare(lane) if self.free > 0 => {
                self.free -= 1;
                self.at(Duration::ZERO, Done::Taken(lane));
            }
            Action::TakeSpare(lane) => self.looking.push(lane),
            Action::Lease(lane) => self.at(self.boot, Done::Leased(lane)),
            Action::Run(lane, item) => {
                let took = (self.duration)(&item);
                self.at(took, Done::Ran(lane, Some(item)));
            }
            Action::Release(lane, _) | Action::Yield(lane) | Action::GiveBack(lane) => {
                self.free_slot();
                self.at(Duration::ZERO, Done::Released(lane));
            }
        }
    }

    fn wait(&mut self) -> Done<I, I> {
        let next = self
            .pending
            .iter()
            .enumerate()
            .min_by_key(|(_, (time, seq, _))| (*time, *seq))
            .map(|(i, _)| i)
            .expect("the scheduler waits only for started actions");
        let (time, _, event) = self.pending.swap_remove(next);
        self.clock.0.set(time);
        event
    }

    fn stopped(&self) -> bool {
        false
    }

    fn unneeded(&mut self, lane: LaneId) {
        if let Some(at) = self.looking.iter().position(|l| *l == lane) {
            self.looking.swap_remove(at);
            self.at(Duration::ZERO, Done::GaveUp(lane));
        }
    }
}

/// Simulates the lanes in virtual time; returns the timeline and the items in the
/// order they ended.
pub fn simulate<I: Clone + 'static>(
    lanes: Lanes<I>,
    capacity: usize,
    boot: Duration,
    duration: impl Fn(&I) -> Duration + 'static,
) -> (Timeline, Vec<I>) {
    let clock = VirtualClock::default();
    let mut exec = Virtual::new(clock.clone(), capacity, boot, duration);
    let outcome = drive(lanes, &mut exec, &clock);
    (outcome.timeline, outcome.done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// (name, kind, seconds), longest first within each kind.
    fn krill_like() -> Vec<(&'static str, &'static str, u64)> {
        vec![
            ("ipad-layout", "iPad", 400),
            ("shelf-share-ipad", "iPad", 100),
            ("modules", "default", 300),
            ("ratings", "default", 200),
            ("search", "default", 100),
            ("trakt", "default", 100),
        ]
    }

    fn run(order: Order, capacity: usize) -> (Timeline, Vec<&'static str>) {
        let items = krill_like();
        let queues = queues(items, |i| i.1.to_owned());
        let devices = BTreeMap::from([("default".to_owned(), 2), ("iPad".to_owned(), 1)]);
        let lanes = lanes(queues, &devices, capacity, order, |k| k == "iPad");
        let (timeline, done) = simulate(lanes, capacity, secs(10), |i| secs(i.2));
        (timeline, done.into_iter().map(|i| i.0).collect())
    }

    #[test]
    fn ipad_lanes_queue_first_and_the_last_lane_waits_for_a_slot() {
        let (timeline, _) = run(Order::IpadFirst, 2);
        let kinds: Vec<&str> = timeline.lanes.iter().map(|l| l.kind.as_str()).collect();
        assert_eq!(kinds, ["iPad", "default", "default"]);
        // iPad: 10 boot + 500; default 1: 10 + 300 + 100 + 100 + ... shares with lane 3.
        // Lane 3 gets the iPad lane's slot at 510, boots until 520.
        assert_eq!(timeline.lanes[2].granted, Some(secs(510)));
        // Lane 2 runs modules (10–310), ratings (310–510), search (510–610); lane 3
        // runs trakt (520–620).
        assert_eq!(timeline.makespan(), Some(secs(610)));
    }

    #[test]
    fn by_name_the_ipad_lane_waits_until_an_iphone_lane_ends() {
        let (timeline, done) = run(Order::Name, 2);
        let kinds: Vec<&str> = timeline.lanes.iter().map(|l| l.kind.as_str()).collect();
        assert_eq!(kinds, ["default", "default", "iPad"]);
        // default lanes: modules 10–310, trakt 310–410 | ratings 10–210, search 210–310.
        // The second lane ends at 310 (queue empty); iPad boots 310–320, runs 500.
        assert_eq!(timeline.makespan(), Some(secs(810)));
        assert_eq!(done.last(), Some(&"shelf-share-ipad"));
    }

    #[test]
    fn a_lane_that_cannot_get_a_device_leaves_its_items_to_the_others() {
        struct FailingLease(Virtual<u64>);
        impl Executor for FailingLease {
            type Item = u64;
            type Output = u64;
            fn start(&mut self, action: Action<u64>) {
                match action {
                    Action::Lease(0) => {
                        self.0.free_slot();
                        self.0.at(
                            Duration::ZERO,
                            Done::Failed(0, anyhow::anyhow!("no device")),
                        );
                    }
                    a => self.0.start(a),
                }
            }
            fn wait(&mut self) -> Done<u64, u64> {
                self.0.wait()
            }
            fn stopped(&self) -> bool {
                false
            }
        }
        let clock = VirtualClock::default();
        let mut exec = FailingLease(Virtual::new(clock.clone(), 2, secs(0), |s| secs(*s)));
        let lanes = Lanes {
            order: vec!["default".into(), "default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([5, 5, 5]))]),
        };
        let outcome = drive(lanes, &mut exec, &clock);
        assert_eq!(outcome.done.len(), 3);
        assert!(outcome.left.is_empty());
        assert_eq!(outcome.errors.len(), 1);
        assert_eq!(outcome.timeline.makespan(), Some(secs(15)));
    }

    /// Lane 0 finds no device for a long time: `Take` steps aside, and ends when the
    /// device comes at `at`, or when the lane is not needed any more.
    struct LateDevice {
        inner: Virtual<u64>,
        at: Duration,
        gave_up: bool,
    }

    impl Executor for LateDevice {
        type Item = u64;
        type Output = u64;
        fn start(&mut self, action: Action<u64>) {
            match action {
                Action::Take(0) => {
                    self.inner.at(Duration::ZERO, Done::SteppedAside(0));
                    self.inner.free -= 1;
                    self.inner.at(self.at, Done::Taken(0));
                }
                a => self.inner.start(a),
            }
        }
        fn wait(&mut self) -> Done<u64, u64> {
            self.inner.wait()
        }
        fn stopped(&self) -> bool {
            false
        }
        fn unneeded(&mut self, lane: LaneId) {
            assert_eq!(lane, 0);
            if std::mem::replace(&mut self.gave_up, true) {
                return;
            }
            self.inner
                .pending
                .retain(|(_, _, e)| !matches!(e, Done::Taken(0)));
            self.inner.at(Duration::ZERO, Done::GaveUp(0));
        }
    }

    fn with_late_device(
        order: [&str; 3],
        items: &[(&str, &[u64])],
        at: u64,
    ) -> (Outcome<u64, u64>, bool) {
        let clock = VirtualClock::default();
        let mut exec = LateDevice {
            inner: Virtual::new(clock.clone(), 3, secs(0), |s| secs(*s)),
            at: secs(at),
            gave_up: false,
        };
        let lanes = Lanes {
            order: order.map(str::to_owned).to_vec(),
            queues: items
                .iter()
                .map(|(k, i)| (k.to_string(), i.iter().copied().collect()))
                .collect(),
        };
        let outcome = drive(lanes, &mut exec, &clock);
        (outcome, exec.gave_up)
    }

    #[test]
    fn a_lane_that_waits_for_a_device_does_not_hold_up_the_next_lanes() {
        let items: [(&str, &[u64]); 2] = [("iPad", &[7]), ("default", &[5, 5])];
        let (outcome, _) = with_late_device(["iPad", "default", "default"], &items, 100);
        assert_eq!(outcome.done, [5, 5, 7]);
        assert_eq!(outcome.timeline.lanes[2].granted, Some(secs(0)));
        assert_eq!(outcome.timeline.lanes[0].granted, Some(secs(100)));
    }

    /// Running the item 0 takes 3 s and finds the items 5 and 4.
    struct Finds(Virtual<u64>);

    impl Executor for Finds {
        type Item = u64;
        type Output = u64;
        fn start(&mut self, action: Action<u64>) {
            match action {
                Action::Run(lane, 0) => self.0.at(
                    secs(3),
                    Done::Found {
                        lane,
                        items: vec![5, 4],
                        lanes: 1,
                    },
                ),
                a => self.0.start(a),
            }
        }
        fn wait(&mut self) -> Done<u64, u64> {
            self.0.wait()
        }
        fn stopped(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_lane_runs_the_items_it_found_before_the_rest_of_its_queue() {
        let clock = VirtualClock::default();
        let mut exec = Finds(Virtual::new(clock.clone(), 1, secs(2), |s| secs(*s)));
        let lanes = Lanes {
            order: vec!["default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0, 7]))]),
        };
        let outcome = drive(lanes, &mut exec, &clock);
        assert_eq!(outcome.done, [5, 4, 7], "finding them is no result");
        assert!(outcome.left.is_empty() && outcome.errors.is_empty());
        // Boot 2, find 3, then the items.
        assert_eq!(outcome.timeline.lanes[0].ended, Some(secs(2 + 3 + 16)));
        assert_eq!(outcome.timeline.items.len(), 3);
    }

    #[test]
    fn a_lane_that_found_nothing_ends() {
        struct FindsNothing(Finds);
        impl Executor for FindsNothing {
            type Item = u64;
            type Output = u64;
            fn start(&mut self, action: Action<u64>) {
                match action {
                    Action::Run(lane, 0) => self.0.0.at(
                        secs(3),
                        Done::Found {
                            lane,
                            items: vec![],
                            lanes: 4,
                        },
                    ),
                    a => self.0.start(a),
                }
            }
            fn wait(&mut self) -> Done<u64, u64> {
                self.0.wait()
            }
            fn stopped(&self) -> bool {
                false
            }
        }
        let clock = VirtualClock::default();
        let virt = Virtual::new(clock.clone(), 1, secs(0), |s| secs(*s));
        let lanes = Lanes {
            order: vec!["default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0]))]),
        };
        let outcome = drive(lanes, &mut FindsNothing(Finds(virt)), &clock);
        assert!(outcome.done.is_empty() && outcome.left.is_empty());
        assert_eq!(outcome.timeline.lanes[0].ended, Some(secs(3)));
    }

    #[test]
    fn a_lane_still_waiting_when_nothing_is_left_for_it_gives_up() {
        let (outcome, gave_up) = with_late_device(["default"; 3], &[("default", &[5, 5, 5])], 1000);
        assert!(gave_up);
        assert_eq!(outcome.done.len(), 3);
        assert!(outcome.left.is_empty() && outcome.errors.is_empty());
        assert_eq!(outcome.timeline.makespan(), Some(secs(10)));
    }

    #[test]
    fn lanes_are_capped_by_slots_devices_and_items() {
        let queues = queues(
            vec![("a", "default"), ("b", "default"), ("c", "iPad")],
            |i| i.1.to_owned(),
        );
        let devices = BTreeMap::from([("default".to_owned(), 3), ("iPad".to_owned(), 1)]);
        let lanes = lanes(queues, &devices, 3, Order::IpadFirst, |k| k == "iPad");
        assert_eq!(lanes.order, ["iPad", "default", "default"]);
    }

    /// Three devices, or as many as `slots`. Item 0 finds the items `found` for up to `lanes`
    /// lanes. Somebody else waits from `wanted_from` on until a device is given back.
    struct Spread {
        inner: Virtual<u64>,
        found: Vec<u64>,
        lanes: usize,
        wanted_from: Option<u64>,
        /// Lanes that cannot boot, or crash when they run something.
        broken: Vec<LaneId>,
        crashes: Vec<LaneId>,
        /// A lane whose device cannot be used any more from a time on.
        spoilt: Option<(LaneId, u64)>,
        /// A lane that looks has found something before it is told to stop.
        too_late: bool,
        yields: Vec<(LaneId, u64)>,
        takes: Vec<LaneId>,
    }

    impl Executor for Spread {
        type Item = u64;
        type Output = u64;
        fn start(&mut self, action: Action<u64>) {
            let failed = |lane| Done::Failed(lane, anyhow::anyhow!("broken"));
            match action {
                Action::Run(lane, 0) => {
                    let (items, lanes) = (self.found.clone(), self.lanes);
                    self.inner.at(secs(3), Done::Found { lane, items, lanes });
                }
                Action::Run(lane, _) if self.crashes.contains(&lane) => {
                    self.inner.at(secs(1), failed(lane));
                }
                Action::Lease(lane) if self.broken.contains(&lane) => {
                    self.inner.free_slot();
                    self.inner.at(Duration::ZERO, failed(lane));
                }
                Action::Yield(lane) => {
                    self.yields.push((lane, self.inner.clock.now().as_secs()));
                    // Whoever waited has the slot now, for 100 s.
                    self.wanted_from = None;
                    self.inner.at(Duration::ZERO, Done::Released(lane));
                }
                action => {
                    if let Action::Take(lane) = action {
                        self.takes.push(lane);
                    }
                    self.inner.start(action);
                }
            }
        }
        fn wait(&mut self) -> Done<u64, u64> {
            self.inner.wait()
        }
        fn stopped(&self) -> bool {
            false
        }
        fn unneeded(&mut self, lane: LaneId) {
            if !self.too_late {
                self.inner.unneeded(lane);
            }
        }
        fn check(&self, lane: LaneId) -> anyhow::Result<()> {
            let now = self.inner.clock.now();
            match self.spoilt {
                Some((l, from)) if l == lane && secs(from) <= now => anyhow::bail!("spoilt"),
                _ => Ok(()),
            }
        }
        fn wanted(&mut self, _: LaneId) -> bool {
            let now = self.inner.clock.now();
            self.wanted_from.is_some_and(|from| secs(from) <= now)
        }
    }

    fn spread(slots: usize, found: &[u64], lanes: usize) -> Spread {
        Spread {
            inner: Virtual::new(VirtualClock::default(), slots, secs(2), |s| secs(*s)),
            found: found.to_vec(),
            lanes,
            wanted_from: None,
            broken: Vec::new(),
            crashes: Vec::new(),
            spoilt: None,
            too_late: false,
            yields: Vec::new(),
            takes: Vec::new(),
        }
    }

    fn drive_spread(exec: &mut Spread) -> Outcome<u64, u64> {
        let lanes = Lanes {
            order: vec!["default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0]))]),
        };
        let clock = exec.inner.clock.clone();
        let mut outcome = drive(lanes, exec, &clock);
        outcome.done.sort_unstable();
        outcome
    }

    /// How many lanes held a device at once, at most.
    fn at_once(timeline: &Timeline) -> usize {
        let holds = |at: Duration| {
            let lanes = timeline.lanes.iter();
            lanes
                .filter(|l| l.granted.is_some_and(|g| g <= at) && l.ended.is_none_or(|e| at < e))
                .count()
        };
        let starts = timeline.lanes.iter().filter_map(|l| l.granted);
        starts.map(holds).max().unwrap_or(0)
    }

    #[test]
    fn work_that_is_found_is_spread_over_as_many_lanes_as_it_may_use() {
        for (slots, lanes, used) in [(8, 1, 1), (8, 3, 3), (2, 3, 2), (8, 9, 5)] {
            let mut exec = spread(slots, &[60, 60, 60, 60, 60], lanes);
            let outcome = drive_spread(&mut exec);
            assert_eq!(outcome.done, [60; 5]);
            assert!(outcome.left.is_empty() && outcome.errors.is_empty());
            assert_eq!(
                at_once(&outcome.timeline),
                used,
                "{slots} slots, {lanes} lanes"
            );
            assert_eq!(exec.takes, [0], "extra lanes never queue");
        }
    }

    #[test]
    fn a_lane_yields_after_its_item_but_never_the_last_one() {
        // Lane 0 runs from 5 on, lane 1 from 7 on. Somebody comes at 10.
        let mut exec = spread(2, &[20, 60, 5, 5], 2);
        exec.wanted_from = Some(10);
        let outcome = drive_spread(&mut exec);
        assert_eq!(exec.yields, [(0, 25)]);
        assert_eq!(outcome.done, [5, 5, 20, 60]);
        assert_eq!(exec.takes, [0]);

        let mut exec = spread(1, &[20, 60, 5, 5], 2);
        exec.wanted_from = Some(10);
        let outcome = drive_spread(&mut exec);
        assert_eq!(exec.yields, [], "its only lane");
        assert_eq!(outcome.done.len(), 4);
    }

    #[test]
    fn a_lane_does_not_yield_while_the_others_only_boot() {
        // Lane 1 takes 100 s to boot; lane 0 ends its first item at 25.
        struct SlowBoot(Spread);
        impl Executor for SlowBoot {
            type Item = u64;
            type Output = u64;
            fn start(&mut self, action: Action<u64>) {
                match action {
                    Action::Lease(1) => self.0.inner.at(secs(100), Done::Leased(1)),
                    action => self.0.start(action),
                }
            }
            fn wait(&mut self) -> Done<u64, u64> {
                self.0.wait()
            }
            fn stopped(&self) -> bool {
                false
            }
            fn unneeded(&mut self, lane: LaneId) {
                self.0.unneeded(lane);
            }
            fn wanted(&mut self, lane: LaneId) -> bool {
                self.0.wanted(lane)
            }
        }
        let mut exec = SlowBoot(spread(2, &[20, 30, 60, 5], 2));
        exec.0.wanted_from = Some(10);
        let lanes = Lanes {
            order: vec!["default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0]))]),
        };
        let clock = exec.0.inner.clock.clone();
        let outcome = drive(lanes, &mut exec, &clock);
        // At 25 and 55 lane 1 may still fail to boot; at 115 it runs.
        assert_eq!(exec.0.yields, []);
        assert_eq!(outcome.done, [20, 30, 5, 60]);
    }

    #[test]
    fn a_lane_with_nothing_left_to_do_ends_without_yielding() {
        let mut exec = spread(2, &[20, 60], 2);
        exec.wanted_from = Some(0);
        let outcome = drive_spread(&mut exec);
        assert_eq!(exec.yields, []);
        assert_eq!(outcome.done, [20, 60]);
    }

    #[test]
    fn an_extra_lane_that_cannot_boot_leaves_the_work_to_the_others() {
        let mut exec = spread(3, &[9, 8, 7, 6], 3);
        exec.broken = vec![1];
        let outcome = drive_spread(&mut exec);
        assert_eq!(outcome.done, [6, 7, 8, 9]);
        assert!(outcome.left.is_empty());
        assert_eq!(outcome.errors.len(), 1, "and it is not tried again");
    }

    #[test]
    fn a_lane_that_crashes_leaves_what_it_did_not_start_to_the_others() {
        for crashes in [0, 1] {
            let mut exec = spread(2, &[9, 8, 7, 6], 2);
            exec.crashes = vec![crashes];
            let outcome = drive_spread(&mut exec);
            assert_eq!(outcome.done.len(), 3, "lane {crashes}");
            assert!(outcome.left.is_empty(), "lane {crashes}");
        }
    }

    #[test]
    fn a_lane_whose_device_is_spoilt_keeps_its_results_and_leaves_the_rest_to_the_others() {
        for spoilt in [0, 1] {
            let mut exec = spread(2, &[9, 8, 7, 6], 2);
            exec.spoilt = Some((spoilt, 6));
            // Not even for somebody who waits: nobody may have the device.
            exec.wanted_from = Some(6);
            let outcome = drive_spread(&mut exec);
            assert_eq!(outcome.done, [6, 7, 8, 9]);
            assert!(outcome.left.is_empty());
            assert_eq!(outcome.errors.len(), 1);
            let ran = outcome.timeline.items.iter().filter(|i| i.lane == spoilt);
            assert_eq!(ran.count(), 1, "lane {spoilt}");
            assert!(exec.yields.iter().all(|y| y.0 != spoilt));
        }
    }

    #[test]
    fn what_the_only_lane_cannot_run_on_its_spoilt_device_is_left() {
        // While it found the items, or with the first of them.
        for (from, done, left) in [(0, &[][..], &[9, 8, 7][..]), (6, &[9], &[8, 7])] {
            let mut exec = spread(1, &[9, 8, 7], 1);
            exec.spoilt = Some((0, from));
            let outcome = drive_spread(&mut exec);
            assert_eq!(outcome.done, done);
            assert_eq!(outcome.left, [("default".to_owned(), left.to_vec())]);
            assert_eq!(outcome.errors.len(), 1);
        }
    }

    #[test]
    fn a_lane_that_found_what_a_crashed_one_left_does_not_use_it() {
        // Lane 2 looks while two slots are taken; lane 1 crashes and leaves its own.
        let mut exec = spread(2, &[9, 8, 7, 6], 3);
        exec.crashes = vec![1];
        exec.too_late = true;
        let outcome = drive_spread(&mut exec);
        assert!(outcome.timeline.lanes[2].granted.is_some());
        assert!(outcome.timeline.items.iter().all(|i| i.lane == 0));
        assert_eq!(outcome.done.len(), 3);
        assert!(outcome.left.is_empty());
    }

    #[test]
    fn lanes_still_yield_after_one_has_crashed() {
        // Lane 1 crashes at 8; lanes 0 and 2 go on, and somebody comes at 10.
        let mut exec = spread(3, &[20, 60, 60, 5, 5], 3);
        exec.crashes = vec![1];
        exec.wanted_from = Some(10);
        let outcome = drive_spread(&mut exec);
        assert_eq!(exec.yields, [(0, 25)]);
        assert_eq!(outcome.done, [5, 5, 20, 60]);
    }

    #[test]
    fn a_run_whose_last_lane_crashes_queues_again_for_the_one_it_gave_away() {
        struct Late(Spread);
        impl Executor for Late {
            type Item = u64;
            type Output = u64;
            fn start(&mut self, action: Action<u64>) {
                match action {
                    Action::Run(1, _) => {
                        let lost = Done::Failed(1, anyhow::anyhow!("crashed"));
                        self.0.inner.at(secs(50), lost);
                    }
                    action => self.0.start(action),
                }
            }
            fn wait(&mut self) -> Done<u64, u64> {
                self.0.wait()
            }
            fn stopped(&self) -> bool {
                false
            }
            fn unneeded(&mut self, lane: LaneId) {
                self.0.unneeded(lane);
            }
            fn wanted(&mut self, lane: LaneId) -> bool {
                self.0.wanted(lane)
            }
        }
        let mut exec = Late(spread(2, &[20, 60, 5, 5], 2));
        exec.0.wanted_from = Some(10);
        let lanes = Lanes {
            order: vec!["default".into()],
            queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0]))]),
        };
        let clock = exec.0.inner.clock.clone();
        let outcome = drive(lanes, &mut exec, &clock);
        assert_eq!(exec.0.yields, [(0, 25)]);
        assert_eq!(exec.0.takes.len(), 2, "it queues again");
        assert_eq!(outcome.done, [20, 5, 5]);
        assert!(outcome.left.is_empty());
    }

    /// Does everything the scheduler asks for in any order, and lets anything fail.
    struct Chaos {
        dice: u64,
        /// Asked for a slot and not got one yet.
        asks: Vec<LaneId>,
        /// Actions under way that end some time.
        doing: Vec<Action<u64>>,
        /// Ends nobody has heard of yet.
        ends: VecDeque<Done<u64, u64>>,
        /// Slots taken and not given back, as whoever counts lock files sees it.
        held: usize,
        most: usize,
        failing: bool,
        failed: usize,
        takes: usize,
        yields: usize,
        stopped: bool,
        steps: usize,
    }

    impl Chaos {
        fn below(&mut self, n: usize) -> usize {
            // SplitMix64.
            self.dice = self.dice.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.dice;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) % n as u64) as usize
        }

        fn fails(&mut self) -> bool {
            let fails = self.failing && self.below(6) == 0;
            self.failed += usize::from(fails);
            fails
        }

        /// Something happens: a lane gets its slot, or an action ends.
        fn happen(&mut self) {
            let n = self.below(self.asks.len() + self.doing.len());
            if n < self.asks.len() {
                let lane = self.asks.swap_remove(n);
                self.held += 1;
                assert!(
                    self.held <= self.most,
                    "{} of {} slots",
                    self.held,
                    self.most
                );
                self.ends.push_back(Done::Taken(lane));
                return;
            }
            let action = self.doing.swap_remove(n - self.asks.len());
            let lost = |lane| Done::Failed(lane, anyhow::anyhow!("chaos"));
            let end = match action {
                Action::Lease(lane) if self.fails() => {
                    self.held -= 1;
                    lost(lane)
                }
                Action::Lease(lane) => Done::Leased(lane),
                Action::Run(lane, 0) => Done::Found {
                    lane,
                    items: (1..=9).collect(),
                    lanes: self.most,
                },
                Action::Run(lane, _) if self.fails() => lost(lane),
                Action::Run(lane, item) => Done::Ran(lane, Some(item)),
                Action::Release(lane, _) | Action::Yield(lane) | Action::GiveBack(lane) => {
                    self.held -= 1;
                    Done::Released(lane)
                }
                Action::Take(_) | Action::TakeSpare(_) => unreachable!("they ask"),
            };
            self.ends.push_back(end);
        }
    }

    impl Executor for Chaos {
        type Item = u64;
        type Output = u64;
        fn start(&mut self, action: Action<u64>) {
            match action {
                Action::Take(lane) => {
                    self.takes += 1;
                    self.asks.push(lane);
                }
                Action::TakeSpare(lane) => self.asks.push(lane),
                Action::Yield(_) => {
                    self.yields += 1;
                    self.doing.push(action);
                }
                action => self.doing.push(action),
            }
        }
        fn wait(&mut self) -> Done<u64, u64> {
            self.steps += 1;
            assert!(self.steps < 1000, "it never ends");
            if self.failing && self.below(200) == 0 {
                self.stopped = true;
            }
            // What happens is heard of now or later.
            while self.ends.is_empty() || (self.below(2) == 0 && !self.doing.is_empty()) {
                self.happen();
            }
            self.ends.pop_front().unwrap()
        }
        fn stopped(&self) -> bool {
            self.stopped
        }
        fn unneeded(&mut self, lane: LaneId) {
            // Or it gets something first.
            if let Some(at) = self.asks.iter().position(|l| *l == lane)
                && self.below(2) == 0
            {
                self.asks.swap_remove(at);
                self.ends.push_back(Done::GaveUp(lane));
            }
        }
        fn wanted(&mut self, _: LaneId) -> bool {
            self.below(3) == 0
        }
    }

    #[test]
    fn a_run_never_has_more_slots_than_it_may_use_whatever_happens() {
        let (mut yields, mut again) = (0, 0);
        for seed in 0..20_000 {
            let mut exec = Chaos {
                dice: seed,
                asks: Vec::new(),
                doing: Vec::new(),
                ends: VecDeque::new(),
                held: 0,
                most: 1 + seed as usize % 5,
                failing: seed % 3 != 0,
                failed: 0,
                takes: 0,
                yields: 0,
                stopped: false,
                steps: 0,
            };
            let lanes = Lanes {
                order: vec!["default".into()],
                queues: BTreeMap::from([("default".to_owned(), VecDeque::from([0]))]),
            };
            let clock = VirtualClock::default();
            let mut outcome = drive(lanes, &mut exec, &clock);
            assert_eq!(exec.held, 0, "seed {seed}");
            // One that queues again does so for one that yielded.
            assert!(exec.takes <= 1 + exec.yields, "seed {seed}");
            if exec.failed == 0 && !exec.stopped {
                outcome.done.sort_unstable();
                assert_eq!(outcome.done, (1..=9).collect::<Vec<_>>(), "seed {seed}");
                assert!(outcome.left.is_empty(), "seed {seed}");
            }
            yields += exec.yields;
            again += exec.takes - 1;
        }
        assert!(
            yields > 1000 && again > 100,
            "{yields} yields, {again} queued again"
        );
    }
}
