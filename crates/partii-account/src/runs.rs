//! One account after the other in the same process: a game that signs somebody out lets go of its
//! `Account` and starts the next one, while the last one's request may still be on its way. The files
//! are the next one's from then on.
//!
//! The last one: its request is answered, and then it asks nothing more; of the files it only removes
//! its own (`Store::put`). The next one reads what's there at once, and writes and asks when the last
//! one is done (`wait_written`, `wait_over`).

use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::{lock, State};

struct One {
    folder: PathBuf,
    n: u64,
    /// The game let go of the account.
    let_go: bool,
    /// And everything from before that is on the disk.
    written: bool,
    /// Its threads that still run.
    threads: u8,
}

/// Every account of this process that isn't over, oldest first.
static ALL: Mutex<(u64, Vec<One>)> = Mutex::new((0, Vec::new()));
static CHANGED: Condvar = Condvar::new();

fn all() -> MutexGuard<'static, (u64, Vec<One>)> {
    ALL.lock().unwrap_or_else(|p| p.into_inner())
}

/// This account's. Ask it without holding the state: the game's frame waits for that one.
pub(crate) fn of(st: &Mutex<State>) -> Run {
    lock(st).run.clone()
}

#[derive(Clone, Default)]
pub(crate) struct Run {
    folder: PathBuf,
    n: u64,
}

impl Run {
    /// An account starts, with the worker's and the disk's thread. Before it reads the files.
    pub(crate) fn new(folder: PathBuf) -> Run {
        let mut all = all();
        all.0 += 1;
        let n = all.0;
        all.1.push(One {
            folder: folder.clone(),
            n,
            let_go: false,
            written: false,
            threads: 2,
        });
        CHANGED.notify_all();
        Run { folder, n }
    }

    fn change(&self, f: impl FnOnce(&mut One)) {
        let mut all = all();
        if let Some(one) = all.1.iter_mut().find(|one| one.n == self.n) {
            f(one);
        }
        all.1.retain(|one| one.threads > 0);
        CHANGED.notify_all();
    }

    pub(crate) fn let_go(&self) {
        self.change(|one| one.let_go = true);
    }

    pub(crate) fn written(&self) {
        self.change(|one| one.written = one.let_go);
    }

    pub(crate) fn thread_over(&self) {
        self.change(|one| one.threads = one.threads.saturating_sub(1));
    }

    pub(crate) fn is_let_go(&self) -> bool {
        all().1.iter().any(|one| one.n == self.n && one.let_go)
    }

    fn in_the_way(&self, all: &[One], most: impl Fn(&One) -> bool) -> bool {
        let last = |one: &&One| one.let_go && one.n < self.n && one.folder == self.folder;
        all.iter().filter(last).any(most)
    }

    fn next(&self, all: &[One]) -> bool {
        all.iter()
            .any(|one| one.n > self.n && one.folder == self.folder)
            && all.iter().any(|one| one.n == self.n && one.let_go)
    }

    /// The game let go of this one, and the next one started.
    pub(crate) fn has_next(&self) -> bool {
        self.next(&all().1)
    }

    /// The same, and everything from before is on the disk: the files are the next one's.
    pub(crate) fn gave_files(&self) -> bool {
        let all = all();
        self.next(&all.1) && all.1.iter().any(|one| one.n == self.n && one.written)
    }

    fn wait(&self, most: Duration, go_on: impl Fn(&[One]) -> bool) {
        let until = Instant::now() + most;
        let mut all = all();
        while go_on(&all.1) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            all = CHANGED
                .wait_timeout(all, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Until the accounts before this one have written what they had.
    pub(crate) fn wait_written(&self, most: Duration) {
        self.wait(most, |all| self.in_the_way(all, |one| !one.written));
    }

    /// Until they are over.
    pub(crate) fn wait_over(&self, most: Duration) {
        self.wait(most, |all| self.in_the_way(all, |_| true));
    }

    /// A pause that ends when the next one starts.
    pub(crate) fn sleep(&self, how_long: Duration) {
        self.wait(how_long, |all| !self.next(all));
    }
}
