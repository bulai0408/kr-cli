//! The moments between two system calls at which another process can come in. Tests act at
//! these moments, on the same thread, so they need neither luck nor sleeps. Outside this
//! crate's unit tests nothing happens there.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Somebody else's ticket is open, but not locked yet.
    TicketOpened,
    /// Somebody else's ticket is about to be removed.
    TicketExpired,
    /// A new ticket is written, but not visible yet.
    TicketWritten,
    /// The record of a slot being given back is gone.
    RecordRemoved,
}

#[cfg(not(test))]
pub(crate) fn at(_: Step) {}

#[cfg(test)]
pub(crate) use tests::at;

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs::{File, TryLockError};
    use std::rc::Rc;

    use jiff::Timestamp;

    use super::Step;
    use crate::{Holder, Pool, Resource, Ticket, Wants};

    const SIM: Resource = Resource::Sim;

    type Act = Box<dyn FnOnce()>;

    thread_local! {
        /// What still has to happen on this thread, in order.
        static PLAN: RefCell<Vec<(Step, Act)>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn at(step: Step) {
        let act = PLAN.with_borrow_mut(|plan| {
            let now = plan.first().is_some_and(|(next, _)| *next == step);
            now.then(|| plan.remove(0).1)
        });
        if let Some(act) = act {
            act();
        }
    }

    /// Does `act` when this thread gets to `step`, once all that was planned before is done.
    fn plan(step: Step, act: impl FnOnce() + 'static) {
        PLAN.with_borrow_mut(|plan| plan.push((step, Box::new(act))));
    }

    /// Does now what was planned for a step that did not come.
    fn do_the_rest() {
        PLAN.take().into_iter().for_each(|(_, act)| act());
    }

    /// One that needs a device too, so that its ticket moves.
    fn waiter(task: &str) -> Holder {
        Holder {
            project: None,
            task: task.into(),
            pid: std::process::id(),
            child_pid: None,
            child_started: None,
            started: Timestamp::now(),
            worktree: Some("/wt".into()),
            limits: None,
            progress: None,
            wants: Some(Wants {
                any_of: vec!["device".into()],
                kind: "default".into(),
                only: None,
            }),
        }
    }

    type Shared = Rc<RefCell<Option<Ticket>>>;

    /// Plans that waiter `a` takes its place back, and then does `then`, while somebody
    /// has opened its old ticket and not locked it yet.
    fn comes_back(pool: &Pool, then: fn(&mut Ticket)) -> Shared {
        let ticket = Shared::default();
        let (pool, shared) = (pool.clone(), Rc::clone(&ticket));
        plan(Step::TicketOpened, move || {
            let mut back = pool.enqueue(SIM, &waiter("a")).unwrap();
            assert!(back.resumed());
            then(&mut back);
            *shared.borrow_mut() = Some(back);
        });
        ticket
    }

    /// Plans that the ticket moves again just before whoever took it for expired removes it.
    fn moves_again(ticket: &Shared, to: fn(&mut Ticket)) {
        let ticket = Rc::clone(ticket);
        plan(Step::TicketExpired, move || {
            to(ticket.borrow_mut().as_mut().unwrap());
        });
    }

    #[test]
    fn a_waiter_that_takes_its_place_back_during_a_look_at_the_queue_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        pool.enqueue(SIM, &waiter("a")).unwrap().leave_reservation();
        let later = pool.enqueue(SIM, &waiter("b")).unwrap();
        let back = comes_back(&pool, |_| {});
        assert_eq!(later.position(1).unwrap(), 1, "`a` is ahead");
        assert_eq!(back.take().unwrap().position(1).unwrap(), 0);
    }

    #[test]
    fn a_look_at_the_queue_keeps_the_ticket_of_a_waiter_that_came_back_and_moved() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        pool.enqueue(SIM, &waiter("a")).unwrap().leave_reservation();
        let back = comes_back(&pool, |t| t.step_aside().unwrap());
        moves_again(&back, |t| t.rejoin().unwrap());
        pool.status(SIM, 1).unwrap();
        do_the_rest();
        // It said "queue ticket disappeared".
        assert_eq!(back.take().unwrap().position(1).unwrap(), 0);
    }

    #[test]
    fn a_look_aside_keeps_the_ticket_of_a_waiter_that_came_back_and_moved() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let mut ticket = pool.enqueue(SIM, &waiter("a")).unwrap();
        ticket.step_aside().unwrap();
        ticket.leave_reservation();
        let back = comes_back(&pool, |t| t.rejoin().unwrap());
        moves_again(&back, |t| t.step_aside().unwrap());
        pool.aside(SIM).unwrap();
        do_the_rest();
        // It was never given the device, and waited for good.
        let given = back.take().unwrap().pick(|_| crate::Free::Yes).unwrap();
        assert_eq!(given.as_deref(), Some("device"));
    }

    #[test]
    fn only_one_of_two_that_come_back_at_once_gets_the_place() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        pool.enqueue(SIM, &waiter("a")).unwrap().leave_reservation();
        let first = comes_back(&pool, |_| {});
        let second = pool.enqueue(SIM, &waiter("a")).unwrap();
        assert!(!second.resumed());
        assert_eq!(first.take().unwrap().position(1).unwrap(), 0);
    }

    #[test]
    fn a_place_is_taken_until_the_new_ticket_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        pool.enqueue(SIM, &waiter("a")).unwrap().leave_reservation();
        let old = crate::ticket_paths(&dir.path().join("sim/queue")).unwrap();
        plan(Step::TicketWritten, move || {
            // Unlocked, somebody else could take the same place now.
            let locked = File::open(&old[0]).unwrap().try_lock();
            assert!(matches!(locked, Err(TryLockError::WouldBlock)));
        });
        let first = pool.enqueue(SIM, &waiter("a")).unwrap();
        assert!(PLAN.take().is_empty(), "it was looked at");
        assert!(first.resumed());
        assert_eq!(first.position(1).unwrap(), 0);
    }

    #[test]
    fn a_new_ticket_is_locked_before_anybody_can_see_it() {
        // Unlocked, it would be the ticket of a waiter that is gone.
        let dir = tempfile::tempdir().unwrap();
        let queue = dir.path().join("sim/queue");
        plan(Step::TicketWritten, move || {
            let files = crate::list(&queue).unwrap();
            assert_eq!(files.len(), 1, "{files:?}");
            assert!(crate::ticket_paths(&queue).unwrap().is_empty(), "visible");
            let locked = File::open(&files[0]).unwrap().try_lock();
            assert!(matches!(locked, Err(TryLockError::WouldBlock)));
        });
        Pool::new(dir.path()).enqueue(SIM, &waiter("a")).unwrap();
        assert!(PLAN.take().is_empty(), "it was looked at");
    }

    #[test]
    fn a_slot_is_given_back_only_after_its_record_is_gone() {
        // Later, it could be the record of the next holder.
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let slot = pool.try_acquire(SIM, 1, &waiter("a")).unwrap().unwrap();
        let during = pool.clone();
        plan(Step::RecordRemoved, move || {
            assert_eq!(during.holder(SIM, 1).unwrap(), None);
            assert!(during.is_held(SIM, 1).unwrap());
        });
        drop(slot);
        assert!(PLAN.take().is_empty(), "it was looked at");
        assert!(!pool.is_held(SIM, 1).unwrap());
    }
}
