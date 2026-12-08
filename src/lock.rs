//! Work on one piece of shared state that must never overlap with itself,
//! named by a key: a class A file's state, a device's own file in a store.
//! Different keys never wait for each other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A key: two names, such as a dataset and a store.
type Key = (String, String);

/// One lock per key, made on first use.
#[derive(Default)]
pub(crate) struct Locks(Mutex<HashMap<Key, Arc<Mutex<()>>>>);

impl Locks {
    /// Runs `work` once no other work under the key (two names, such as a
    /// dataset and a store) is running, holding the key meanwhile. Work under
    /// a key must not start more work under the same key: it would wait for
    /// itself.
    pub(crate) fn one_at_a_time<T>(&self, (a, b): (&str, &str), work: impl FnOnce() -> T) -> T {
        let lock = self.0.lock().unwrap().entry((a.to_string(), b.to_string())).or_default().clone();
        // A panic in earlier work leaves nothing half done here to guard.
        let _held = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        work()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn work_under_one_key_never_overlaps_and_other_keys_go_on() {
        let locks = Arc::new(Locks::default());
        let (inside, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let (locks, inside, most) = (locks.clone(), inside.clone(), most.clone());
                std::thread::spawn(move || {
                    locks.one_at_a_time(("a", "x"), || {
                        most.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(5));
                        inside.fetch_sub(1, Ordering::SeqCst);
                    })
                })
            })
            .collect();
        workers.into_iter().for_each(|w| w.join().unwrap());
        assert_eq!(most.load(Ordering::SeqCst), 1);
        assert_eq!(locks.one_at_a_time(("a", "x"), || locks.one_at_a_time(("b", "x"), || 7)), 7, "another key does not wait");
    }
}
