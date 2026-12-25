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
}
