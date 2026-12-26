//! A stand-in for the system's processes. IDs are given out as a test says, so an ID can get a
//! new owner at the very moment that matters. No signal leaves it.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use crate::{Identity, Sent, System};

type Hook = Box<dyn FnOnce(&Kernel)>;

#[derive(Clone)]
struct Process {
    pid: u32,
    group: u32,
    /// Its parent now, which changes when that ends.
    parent: u64,
    identity: Identity,
    ignores_term: bool,
    exits: bool,
}

#[derive(Default)]
pub struct Kernel {
    /// By unique ID.
    processes: RefCell<BTreeMap<u64, Process>>,
    last_unique: Cell<u64>,
    last_version: Cell<i32>,
    sent: RefCell<Vec<(u64, i32)>>,
    after_list: RefCell<Option<Hook>>,
    before_children: RefCell<Option<Hook>>,
    before_signal: RefCell<Option<Hook>>,
}

const LAUNCHD: u64 = 1;

impl Kernel {
    /// Has launchd and nothing else.
    pub fn new() -> Self {
        let kernel = Self::default();
        assert_eq!(kernel.add(1, 1, 0), LAUNCHD);
        kernel.last_unique.set(1000);
        kernel
    }

    fn add(&self, pid: u32, group: u32, parent: u64) -> u64 {
        assert!(self.unique(pid).is_none(), "{pid} is taken");
        let unique = self.last_unique.get() + 1;
        self.last_unique.set(unique);
        let process = Process {
            pid,
            group,
            parent,
            identity: Identity {
                unique,
                parent,
                version: self.next_version(),
            },
            ignores_term: false,
            exits: false,
        };
        self.processes.borrow_mut().insert(unique, process);
        unique
    }

    fn next_version(&self) -> i32 {
        self.last_version.set(self.last_version.get() + 1);
        self.last_version.get()
    }

    fn change(&self, unique: u64, how: impl FnOnce(&mut Process)) {
        how(self.processes.borrow_mut().get_mut(&unique).unwrap());
    }

    fn unique(&self, pid: u32) -> Option<u64> {
        self.find(|p| p.pid == pid).first().map(|p| p.1)
    }

    fn find(&self, fits: impl Fn(&Process) -> bool) -> Vec<(u32, u64)> {
        let processes = self.processes.borrow();
        let found = processes.iter().filter(|(_, p)| fits(p));
        found.map(|(unique, p)| (p.pid, *unique)).collect()
    }

    /// A process that leads group `pid`, started by one that is not in the tree. Returns its
    /// unique ID, as all of these do.
    pub fn command(&self, pid: u32) -> u64 {
        self.add(pid, pid, LAUNCHD)
    }

    pub fn fork(&self, parent: u64, pid: u32) -> u64 {
        let group = self.processes.borrow()[&parent].group;
        self.add(pid, group, parent)
    }

    /// Others start as many processes meanwhile.
    pub fn others_fork(&self, count: u64) {
        self.last_unique.set(self.last_unique.get() + count);
    }

    /// The system says nothing about it any more, but its children are still its own. The rest
    /// comes with [`Self::exit`].
    pub fn begin_exit(&self, unique: u64) {
        self.change(unique, |p| p.exits = true);
    }

    pub fn exit(&self, unique: u64) {
        let mut processes = self.processes.borrow_mut();
        processes.remove(&unique).unwrap();
        for p in processes.values_mut().filter(|p| p.parent == unique) {
            p.parent = LAUNCHD;
        }
    }

    /// It becomes another program: a new version, and its parent is whoever that is now.
    pub fn exec(&self, unique: u64) {
        let version = self.next_version();
        self.change(unique, |p| {
            p.identity.version = version;
            p.identity.parent = p.parent;
        });
    }

    pub fn move_to_group(&self, unique: u64, group: u32) {
        self.change(unique, |p| p.group = group);
    }

    pub fn ignore_term(&self, unique: u64) {
        self.change(unique, |p| p.ignores_term = true);
    }

    /// Runs once a group has been listed the next time.
    pub fn after_next_list(&self, hook: impl FnOnce(&Kernel) + 'static) {
        *self.after_list.borrow_mut() = Some(Box::new(hook));
    }

    /// Runs before children are listed the next time.
    pub fn before_next_children(&self, hook: impl FnOnce(&Kernel) + 'static) {
        *self.before_children.borrow_mut() = Some(Box::new(hook));
    }

    /// Runs when kr has decided on the next signal, before it goes out.
    pub fn before_next_signal(&self, hook: impl FnOnce(&Kernel) + 'static) {
        *self.before_signal.borrow_mut() = Some(Box::new(hook));
    }

    pub fn is_there(&self, unique: u64) -> bool {
        self.processes.borrow().contains_key(&unique)
    }

    /// What kill(2) does with a group. False if nobody is in it.
    pub fn signal_group(&self, group: u32, signal: i32) -> bool {
        let members = self.find(|p| p.group == group);
        for (_, unique) in &members {
            self.deliver(*unique, signal);
        }
        !members.is_empty()
    }

    fn deliver(&self, unique: u64, signal: i32) {
        self.sent.borrow_mut().push((unique, signal));
        let ignored = self.processes.borrow()[&unique].ignores_term;
        if signal == libc::SIGKILL || !ignored {
            self.exit(unique);
        }
    }

    /// The signals processes got, by unique ID.
    pub fn sent(&self) -> Vec<(u64, i32)> {
        self.sent.borrow().clone()
    }
}

impl System for Kernel {
    fn identity(&self, pid: u32) -> Option<Identity> {
        let unique = self.unique(pid)?;
        let process = &self.processes.borrow()[&unique];
        (!process.exits).then_some(process.identity)
    }

    fn group(&self, pgid: u32) -> Vec<u32> {
        let group = self.find(|p| p.group == pgid);
        let hook = self.after_list.take();
        if let Some(hook) = hook {
            hook(self);
        }
        group.into_iter().map(|(pid, _)| pid).collect()
    }

    fn children(&self, pid: u32) -> Vec<u32> {
        let hook = self.before_children.take();
        if let Some(hook) = hook {
            hook(self);
        }
        let parent = self.unique(pid);
        let children = self.find(|p| Some(p.parent) == parent);
        children.into_iter().map(|(pid, _)| pid).collect()
    }

    fn cpu(&self, _: u32) -> Option<u64> {
        Some(0)
    }

    fn signal(&self, pid: u32, version: i32, signal: i32) -> Sent {
        let hook = self.before_signal.take();
        if let Some(hook) = hook {
            hook(self);
        }
        let Some(unique) = self.unique(pid) else {
            return Sent::NotThere;
        };
        let process = self.processes.borrow()[&unique].clone();
        if process.identity.version != version {
            return Sent::NotThere;
        }
        self.deliver(unique, signal);
        Sent::Yes
    }
}
