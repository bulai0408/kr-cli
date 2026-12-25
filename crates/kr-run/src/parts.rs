//! Items and their parts (ADR 0035). An item is what a run reports: a scenario, a suite
//! or a test class. A part is what a lane runs: one `test-without-building` call with
//! some of an item's tests, on one device. [`OpenItems`] keeps how the parts ended until
//! an item's last one has.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Which part of which item a part is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartOf {
    /// The item's number in its run. Not its name: a run can be asked for an item twice.
    pub item: usize,
    pub index: usize,
    /// How many parts the item has.
    pub count: usize,
}

impl PartOf {
    /// The only part of `item`.
    pub fn whole(item: usize) -> Self {
        Self {
            item,
            index: 0,
            count: 1,
        }
    }
}

/// How one part ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartEnd<R> {
    /// It has a result, passed or not.
    Done(R),
    /// A stop signal ended it midway.
    Interrupted,
    /// A stop signal came before it started.
    NotStarted,
}

/// How an item ended, once all its parts have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemEnd<R> {
    /// Every part has a result: they are here in the order of the parts, whichever ended
    /// first, with the time from the first part's start to the last one's end.
    Done(Vec<R>, Duration),
    /// A stop signal left some of its tests without a result, so the item has none.
    Interrupted,
    /// None of its parts started.
    NotStarted,
}

/// The items with parts that have not ended yet, by number.
#[derive(Debug)]
pub struct OpenItems<R>(BTreeMap<usize, Open<R>>);

#[derive(Debug)]
struct Open<R> {
    started: Option<Instant>,
    ends: BTreeMap<usize, PartEnd<R>>,
}

impl<R> Default for OpenItems<R> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<R> OpenItems<R> {
    fn open(&mut self, item: usize) -> &mut Open<R> {
        self.0.entry(item).or_insert_with(|| Open {
            started: None,
            ends: BTreeMap::new(),
        })
    }

    /// A part starts. True if it is the first one of its item to.
    pub fn start(&mut self, part: PartOf) -> bool {
        let open = self.open(part.item);
        let first = open.started.is_none();
        open.started.get_or_insert_with(Instant::now);
        first
    }

    /// Records how a part ended. Returns how its item did if it was the last.
    pub fn end(&mut self, part: PartOf, end: PartEnd<R>) -> Option<ItemEnd<R>> {
        let open = self.open(part.item);
        open.ends.insert(part.index, end);
        if open.ends.len() < part.count {
            return None;
        }
        let Open { started, ends } = self.0.remove(&part.item)?;
        if ends.values().all(|e| matches!(e, PartEnd::NotStarted)) {
            return Some(ItemEnd::NotStarted);
        }
        let mut results = Vec::with_capacity(ends.len());
        for end in ends.into_values() {
            match end {
                PartEnd::Done(r) => results.push(r),
                PartEnd::Interrupted | PartEnd::NotStarted => return Some(ItemEnd::Interrupted),
            }
        }
        let took = started.map_or(Duration::ZERO, |s| s.elapsed());
        Some(ItemEnd::Done(results, took))
    }
}

/// How long a test without history is taken to last when none of its target has any.
const UNKNOWN: Duration = Duration::from_secs(30);

/// The test target of a filter or a test.
pub fn target_of(name: &str) -> &str {
    name.split('/').next().unwrap_or(name)
}

/// The class of a test: "Target/Class" for "Target/Class/test()".
pub fn class_of(test: &str) -> &str {
    test.rsplit_once('/').map_or(test, |(class, _)| class)
}

/// How long each test took when it passed, the latest last.
#[derive(Debug, Clone, Default)]
pub struct History(BTreeMap<String, Vec<Duration>>);

impl History {
    pub fn passed(&mut self, test: &str, took: Duration) {
        self.0.entry(test.to_owned()).or_default().push(took);
    }

    fn known(&self, test: &str) -> Option<Duration> {
        let passes = self.0.get(test)?;
        let recent = &passes[passes.len().saturating_sub(5)..];
        Some(recent.iter().sum::<Duration>() / recent.len() as u32)
    }

    /// How long a test should take: the mean of its last five passes; without any, the
    /// median of its target's tests. Not of the whole project's: unit tests take
    /// milliseconds, UI tests many seconds.
    pub fn estimate(&self, test: &str) -> Duration {
        let alike = || {
            let alike = self.0.keys().filter(|t| target_of(t) == target_of(test));
            let mut known: Vec<Duration> = alike.filter_map(|t| self.known(t)).collect();
            known.sort();
            known.get(known.len() / 2).copied()
        };
        self.known(test).or_else(alike).unwrap_or(UNKNOWN)
    }
}

/// The shortest part worth a device of its own. Another device costs about 18 s before its
/// first test (boot, first launch, xcodebuild), so it runs tests three quarters of the time.
pub const MIN_PART: Duration = Duration::from_secs(60);

/// A part to run: some tests of one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned<T> {
    pub of: PartOf,
    pub tests: Vec<T>,
    /// The sum of its tests' estimates.
    pub estimate: Duration,
}

/// How many devices one run of named tests may use at once: half the `sim` capacity, rounded
/// up, so that others find a slot; no more than there are of its kind, and none that would
/// have less than [`MIN_PART`] to do (ADR 0035 §3). At least one.
pub fn most_lanes(capacity: usize, devices: usize, total: Duration) -> usize {
    lanes_up_to(capacity.div_ceil(2), devices, total)
}

/// The same with another bound than half the capacity, for `kr simulate`.
pub fn lanes_up_to(most: usize, devices: usize, total: Duration) -> usize {
    let worth = total.div_duration_f64(MIN_PART) as usize;
    most.min(devices).min(worth).max(1)
}

/// Splits items into parts for `lanes` devices, longest first. `items` are the tests of
/// each item with how long each should take. An item longer than an even share of the
/// lanes becomes several parts, of neighbouring tests in their order; none is planned
/// shorter than [`MIN_PART`], unless the item itself is.
pub fn split<T>(items: Vec<Vec<(T, Duration)>>, lanes: usize) -> Vec<Planned<T>> {
    let sum = |tests: &[(T, Duration)]| tests.iter().map(|t| t.1).sum::<Duration>();
    let total: Duration = items.iter().map(|tests| sum(tests)).sum();
    let share = total / u32::try_from(lanes.max(1)).unwrap_or(u32::MAX);
    let mut parts = Vec::new();
    for (item, tests) in items.into_iter().enumerate() {
        let all = sum(&tests);
        let wanted = all.div_duration_f64(share).ceil() as usize;
        let most = all.div_duration_f64(MIN_PART) as usize;
        let count = wanted.min(most).min(tests.len()).max(1);
        let mut chunks: Vec<(Vec<T>, Duration)> = vec![(Vec::new(), Duration::ZERO)];
        let mut before = Duration::ZERO;
        for (test, takes) in tests {
            // A test belongs to the chunk its middle falls into.
            let end = all.mul_f64(chunks.len() as f64 / count as f64);
            let last = chunks.last().expect("at least one chunk");
            if chunks.len() < count && !last.0.is_empty() && before + takes / 2 > end {
                chunks.push((Vec::new(), Duration::ZERO));
            }
            let last = chunks.last_mut().expect("at least one chunk");
            last.0.push(test);
            last.1 += takes;
            before += takes;
        }
        let count = chunks.len();
        parts.extend(
            chunks
                .into_iter()
                .enumerate()
                .map(|(index, (tests, estimate))| Planned {
                    of: PartOf { item, index, count },
                    tests,
                    estimate,
                }),
        );
    }
    parts.sort_by_key(|p| std::cmp::Reverse(p.estimate));
    parts
}

/// The names in `selected` that `accounted` has no entry for. A name selected twice needs
/// two: a run must be able to say of every item it was asked for how it ended.
pub fn unaccounted<'a>(
    selected: impl IntoIterator<Item = &'a str>,
    accounted: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let mut accounted: Vec<&str> = accounted.into_iter().collect();
    selected
        .into_iter()
        .filter(
            |name| match accounted.iter().position(|other| other == name) {
                Some(at) => {
                    accounted.swap_remove(at);
                    false
                }
                None => true,
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::PartEnd::{Done, Interrupted, NotStarted};
    use super::*;

    fn part(index: usize, count: usize) -> PartOf {
        PartOf {
            item: 0,
            index,
            count,
        }
    }

    /// Ends `ends` as the parts of one item, in the given order of indexes.
    fn item(ends: Vec<(usize, PartEnd<&'static str>)>) -> ItemEnd<&'static str> {
        let mut items = OpenItems::default();
        let count = ends.len();
        let mut whole = None;
        for (n, (index, end)) in ends.into_iter().enumerate() {
            whole = items.end(part(index, count), end);
            assert_eq!(
                whole.is_some(),
                n + 1 == count,
                "only the last part ends it"
            );
        }
        whole.unwrap()
    }

    #[test]
    fn an_item_with_one_part_ends_with_it() {
        let mut items = OpenItems::default();
        assert!(items.start(PartOf::whole(0)));
        match items.end(PartOf::whole(0), Done("r")) {
            Some(ItemEnd::Done(results, _)) => assert_eq!(results, ["r"]),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            items.end(PartOf::whole(1), NotStarted),
            Some(ItemEnd::NotStarted)
        );
        assert_eq!(
            items.end(PartOf::whole(2), Interrupted),
            Some(ItemEnd::Interrupted)
        );
    }

    #[test]
    fn the_results_come_in_the_order_of_the_parts_not_of_their_ends() {
        let end = item(vec![(2, Done("c")), (0, Done("a")), (1, Done("b"))]);
        assert!(matches!(end, ItemEnd::Done(r, _) if r == ["a", "b", "c"]));
    }

    #[test]
    fn a_stop_leaves_an_item_without_a_result_unless_every_part_has_one() {
        assert_eq!(
            item(vec![(0, Done("a")), (1, Interrupted)]),
            ItemEnd::Interrupted
        );
        // The first part finished, the second never ran: some tests have no result.
        assert_eq!(
            item(vec![(0, Done("a")), (1, NotStarted)]),
            ItemEnd::Interrupted
        );
        assert_eq!(
            item(vec![(0, NotStarted), (1, NotStarted)]),
            ItemEnd::NotStarted
        );
    }

    /// One item per list of seconds; its tests are named by item and place: "1.0".
    fn items(seconds: &[&[u64]]) -> Vec<Vec<(String, Duration)>> {
        let item = |(i, tests): (usize, &&[u64])| {
            let test = |(t, s): (usize, &u64)| (format!("{i}.{t}"), Duration::from_secs(*s));
            tests.iter().enumerate().map(test).collect()
        };
        seconds.iter().enumerate().map(item).collect()
    }

    /// (item, index, count, tests, seconds) of each part.
    fn plan(seconds: &[&[u64]], lanes: usize) -> Vec<(usize, usize, usize, Vec<String>, u64)> {
        split(items(seconds), lanes)
            .into_iter()
            .map(|p| {
                let PartOf { item, index, count } = p.of;
                (item, index, count, p.tests, p.estimate.as_secs())
            })
            .collect()
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn one_lane_runs_every_item_whole_longest_first() {
        assert_eq!(
            plan(&[&[20], &[300, 200], &[50]], 1),
            [
                (1, 0, 1, names(&["1.0", "1.1"]), 500),
                (2, 0, 1, names(&["2.0"]), 50),
                (0, 0, 1, names(&["0.0"]), 20),
            ]
        );
    }

    #[test]
    fn an_item_longer_than_a_lanes_share_is_split_between_neighbours() {
        // 480 s on 4 lanes: 120 s each.
        assert_eq!(
            plan(&[&[60, 60, 60, 60, 60, 60], &[120]], 4),
            [
                (0, 0, 3, names(&["0.0", "0.1"]), 120),
                (0, 1, 3, names(&["0.2", "0.3"]), 120),
                (0, 2, 3, names(&["0.4", "0.5"]), 120),
                (1, 0, 1, names(&["1.0"]), 120),
            ]
        );
    }

    #[test]
    fn no_part_is_planned_shorter_than_worth_a_device() {
        // Just over a minute would be two halves; twice that is two parts, not four.
        assert_eq!(plan(&[&[31, 31]], 4).len(), 1);
        assert_eq!(plan(&[&[30, 30, 30, 30]], 4).len(), 2);
        // One test cannot be split, however long.
        assert_eq!(plan(&[&[600]], 4).len(), 1);
    }

    #[test]
    fn the_parts_of_an_item_have_all_its_tests_once_and_in_order() {
        let uneven: &[u64] = &[5, 200, 3, 3, 90, 1, 70, 44, 0, 130, 12];
        let long_first: &[u64] = &[400, 50, 50];
        let all = [uneven, long_first, &[10], &[]];
        for lanes in 1..8 {
            let mut parts = split(items(&all), lanes);
            parts.sort_by_key(|p| (p.of.item, p.of.index));
            for (item, tests) in items(&all).into_iter().enumerate() {
                let of_item: Vec<_> = parts.iter().filter(|p| p.of.item == item).collect();
                for (n, p) in of_item.iter().enumerate() {
                    assert_eq!((p.of.index, p.of.count), (n, of_item.len()));
                    assert!(!p.tests.is_empty() || tests.is_empty());
                }
                let ran: Vec<&String> = of_item.iter().flat_map(|p| &p.tests).collect();
                let expected: Vec<&String> = tests.iter().map(|t| &t.0).collect();
                assert_eq!(ran, expected, "{lanes} lanes");
            }
        }
    }

    #[test]
    fn every_selected_item_needs_its_own_account() {
        assert!(unaccounted(["a", "b"], ["b", "a"]).is_empty());
        assert_eq!(unaccounted(["a", "b", "c"], ["b"]), ["a", "c"]);
        assert_eq!(unaccounted(["a", "a"], ["a"]), ["a"]);
    }

    #[test]
    fn an_item_starts_with_its_first_part_and_lasts_until_its_last() {
        let mut items = OpenItems::default();
        assert!(items.start(part(0, 2)));
        assert!(
            items.start(PartOf::whole(1)),
            "another item has its own start"
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(!items.start(part(1, 2)));
        assert_eq!(items.end(part(1, 2), Done(())), None);
        match items.end(part(0, 2), Done(())) {
            Some(ItemEnd::Done(_, took)) => assert!(took >= Duration::from_millis(20)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_run_uses_at_most_half_the_slots_and_no_device_for_less_than_a_minute() {
        let hour = Duration::from_secs(3600);
        for (capacity, half) in [(1, 1), (2, 1), (3, 2), (5, 3), (8, 4)] {
            assert_eq!(most_lanes(capacity, 9, hour), half, "sim {capacity}");
        }
        assert_eq!(most_lanes(8, 2, hour), 2, "two devices");
        for (seconds, lanes) in [(0, 1), (119, 1), (120, 2), (200, 3)] {
            let total = Duration::from_secs(seconds);
            assert_eq!(most_lanes(8, 9, total), lanes, "{seconds} s");
        }
    }

    #[test]
    fn a_test_should_take_what_it_took_lately_or_what_its_target_does() {
        let secs = Duration::from_secs;
        let mut history = History::default();
        assert_eq!(history.estimate("UI/A/one()"), UNKNOWN);
        for took in [600, 10, 10, 20, 30, 30] {
            history.passed("UI/A/one()", secs(took));
        }
        assert_eq!(history.estimate("UI/A/one()"), secs(20), "the last five");
        history.passed("UI/B/two()", secs(40));
        history.passed("UI/B/three()", secs(90));
        history.passed("Unit/C/fast()", secs(0));
        assert_eq!(history.estimate("UI/D/new()"), secs(40), "the median");
        assert_eq!(history.estimate("Other/D/new()"), UNKNOWN);
    }
}
