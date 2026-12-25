//! Leaf locks: mutexes no thread holds while it takes another leaf lock. Code under a leaf
//! lock reads or writes the data it guards and calls nothing that may lock: never a link, a
//! host tool, the daemon's state, or another leaf. Debug builds check it: taking a leaf lock
//! while this thread holds another panics, naming both.

use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard};

thread_local! {
    /// The leaf lock this thread holds, by name.
    static HELD: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// A held leaf lock: its guard, released (and the thread's mark cleared) on drop.
pub struct Leaf<'a, T> {
    guard: Option<MutexGuard<'a, T>>,
}

/// Take `m`, a leaf lock named `name` (a poisoned lock is taken as is).
pub fn lock<'a, T>(m: &'a Mutex<T>, name: &'static str) -> Leaf<'a, T> {
    enter(name);
    Leaf {
        guard: Some(m.lock().unwrap_or_else(|p| p.into_inner())),
    }
}

fn enter(name: &'static str) {
    if cfg!(debug_assertions) {
        HELD.with(|h| {
            if let Some(held) = h.get() {
                panic!("leaf lock {name} taken while holding {held}");
            }
            h.set(Some(name));
        });
    }
}

fn leave() {
    if cfg!(debug_assertions) {
        HELD.with(|h| h.set(None));
    }
}

impl<'a, T> Leaf<'a, T> {
    /// Wait on `cv` with this lock, as [`Condvar::wait`].
    pub fn wait(mut self, cv: &Condvar) -> Leaf<'a, T> {
        let g = self.guard.take().expect("a held leaf lock");
        let g = cv.wait(g).unwrap_or_else(|p| p.into_inner());
        self.guard = Some(g);
        self
    }
}

impl<T> Deref for Leaf<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_ref().expect("a held leaf lock")
    }
}

impl<T> DerefMut for Leaf<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("a held leaf lock")
    }
}

impl<T> Drop for Leaf<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_taken_one_after_another() {
        let (a, b) = (Mutex::new(1), Mutex::new(2));
        let x = *lock(&a, "a");
        let y = *lock(&b, "b");
        assert_eq!(x + y, 3);
        let g = lock(&a, "a");
        drop(g);
        assert_eq!(*lock(&b, "b"), 2);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn a_leaf_under_another_panics() {
        let (a, b) = (Mutex::new(1), Mutex::new(2));
        let res = std::panic::catch_unwind(|| {
            let _x = lock(&a, "a");
            let _y = lock(&b, "b");
        });
        let msg = res.unwrap_err();
        let msg = msg.downcast_ref::<String>().unwrap();
        assert_eq!(msg, "leaf lock b taken while holding a");
        assert_eq!(*lock(&a, "a"), 1, "the mark went with the unwind");
    }

    #[test]
    fn wait_keeps_the_lock_marked_and_returns_it() {
        let m = std::sync::Arc::new((Mutex::new(false), Condvar::new()));
        let m2 = m.clone();
        let t = std::thread::spawn(move || {
            *lock(&m2.0, "m") = true;
            m2.1.notify_all();
        });
        let mut g = lock(&m.0, "m");
        while !*g {
            g = g.wait(&m.1);
        }
        drop(g);
        t.join().unwrap();
    }
}
