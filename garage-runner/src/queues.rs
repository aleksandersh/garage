use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default)]
pub struct Queues {
    locked: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug)]
pub struct QueueLocks {
    queues: Queues,
    names: Vec<String>,
}

impl Queues {
    pub fn try_lock(&self, names: BTreeSet<String>) -> Option<QueueLocks> {
        let mut locked = self.locked.lock().expect("queues lock");
        let mut taken = Vec::with_capacity(names.len());
        for name in names {
            if !locked.insert(name.clone()) {
                for name in &taken {
                    locked.remove(name);
                }
                return None;
            }
            taken.push(name);
        }
        Some(QueueLocks {
            queues: self.clone(),
            names: taken,
        })
    }

    fn release(&self, names: &[String]) {
        let mut locked = self.locked.lock().expect("queues lock");
        for name in names {
            locked.remove(name);
        }
    }
}

impl Drop for QueueLocks {
    fn drop(&mut self) {
        self.queues.release(&self.names);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Queues {
        fn is_locked(&self, name: &str) -> bool {
            self.locked.lock().expect("queues lock").contains(name)
        }
    }

    impl QueueLocks {
        fn names(&self) -> &[String] {
            &self.names
        }
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    #[test]
    fn locks_every_queue_in_sorted_order() {
        let queues = Queues::default();

        let locks = queues.try_lock(names(&["tests", "b", "a"])).unwrap();

        assert_eq!(locks.names(), ["a", "b", "tests"]);
        for name in ["a", "b", "tests"] {
            assert!(queues.is_locked(name), "{name}");
        }
    }

    #[test]
    fn no_queues_take_no_locks_and_never_fail() {
        let queues = Queues::default();
        let _held = queues.try_lock(names(&["tests"])).unwrap();

        let first = queues.try_lock(BTreeSet::new()).unwrap();
        let second = queues.try_lock(BTreeSet::new()).unwrap();

        assert_eq!(first.names(), [] as [String; 0]);
        assert_eq!(second.names(), [] as [String; 0]);
    }

    #[test]
    fn a_queue_holds_one_lock_at_a_time() {
        let queues = Queues::default();
        let _held = queues.try_lock(names(&["tests"])).unwrap();

        assert!(queues.try_lock(names(&["tests"])).is_none());
    }

    #[test]
    fn failed_lock_releases_the_queues_taken_for_the_attempt() {
        let queues = Queues::default();
        let _held = queues.try_lock(names(&["b"])).unwrap();

        assert!(queues.try_lock(names(&["b", "a"])).is_none());

        assert!(!queues.is_locked("a"));
        assert!(queues.is_locked("b"));
        let other = queues.try_lock(names(&["a"])).unwrap();
        assert_eq!(other.names(), ["a"]);
    }

    #[test]
    fn same_queues_in_a_different_order_conflict() {
        let queues = Queues::default();
        let _first = queues.try_lock(names(&["x", "y"])).unwrap();

        assert!(queues.try_lock(names(&["y", "x"])).is_none());
        assert!(queues.try_lock(names(&["y"])).is_none());
    }

    #[test]
    fn dropping_the_locks_frees_their_queues() {
        let queues = Queues::default();
        let locks = queues.try_lock(names(&["a", "b"])).unwrap();

        drop(locks);

        assert!(!queues.is_locked("a"));
        assert!(!queues.is_locked("b"));
        assert!(queues.try_lock(names(&["a", "b"])).is_some());
    }

    #[test]
    fn crashing_holder_frees_its_queues() {
        let queues = Queues::default();
        let holder = queues.clone();

        let crashed = std::thread::spawn(move || {
            let _locks = holder.try_lock(names(&["tests"])).unwrap();
            panic!("step crashed");
        })
        .join();

        assert!(crashed.is_err());
        assert!(!queues.is_locked("tests"));
    }

    #[test]
    fn names_are_compared_exactly() {
        let queues = Queues::default();
        let _held = queues.try_lock(names(&["tests"])).unwrap();

        for other in ["Tests", " tests", "tests "] {
            assert!(queues.try_lock(names(&[other])).is_some(), "{other:?}");
        }
    }

    #[test]
    fn independent_queues_lock_at_the_same_time() {
        let queues = Queues::default();

        let w1 = queues.try_lock(names(&["w1-code"])).unwrap();
        let w2 = queues.try_lock(names(&["w2-code"])).unwrap();

        assert_eq!(w1.names(), ["w1-code"]);
        assert_eq!(w2.names(), ["w2-code"]);
    }
}
