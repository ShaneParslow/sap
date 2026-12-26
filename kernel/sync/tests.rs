//! What must hold in every order in which CPUs may run and see each other's writes. `loom`
//! runs each test in all of them, with a thread for each CPU, and fails if any goes wrong.

use std::sync::Arc;

use loom::cell::UnsafeCell;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread;

use crate::{Lock, Presence, Sequence};

/// Something that a lock protects. `loom` fails if two threads are at `value` at once, or
/// one doesn't see what the other left.
struct Counter {
    lock: Lock,
    value: UnsafeCell<usize>,
}

// SAFETY: `value` is only used with the lock.
unsafe impl Sync for Counter {}
// SAFETY: as above.
unsafe impl Send for Counter {}

impl Counter {
    fn add_one(&self) {
        self.lock.lock(|| {});
        // SAFETY: this thread has the lock.
        self.value.with_mut(|value| unsafe { *value += 1 });
        self.lock.unlock();
    }
}

/// With two threads, as two that wait would let each other go first without end.
#[test]
fn one_has_the_lock() {
    loom::model(|| {
        let counter = Arc::new(Counter {
            lock: Lock::new(),
            value: UnsafeCell::new(0),
        });
        let other = {
            let counter = counter.clone();
            thread::spawn(move || {
                counter.add_one();
                counter.add_one();
            })
        };
        counter.add_one();
        counter.add_one();
        other.join().unwrap();

        // SAFETY: the other thread has ended.
        counter.value.with(|value| assert_eq!(unsafe { *value }, 4));
        assert!(!counter.lock.is_taken());
    });
}

#[test]
fn a_copy_is_of_one_version() {
    loom::model(|| {
        let shared = Arc::new((Sequence::new(), AtomicUsize::new(0), AtomicUsize::new(0)));
        let writer = {
            let shared = shared.clone();
            thread::spawn(move || {
                let (sequence, first, second) = &*shared;
                sequence.write(|| {
                    first.store(1, Ordering::Relaxed);
                    second.store(1, Ordering::Relaxed);
                });
            })
        };

        let (sequence, first, second) = &*shared;
        let copy = sequence.read(|| {
            let first = first.load(Ordering::Relaxed);
            (first, second.load(Ordering::Relaxed))
        });
        assert_eq!(copy.0, copy.1);
        writer.join().unwrap();
    });
}

/// One CPU finds an object through a slot and uses it; another empties the slot, waits, and
/// uses the object's memory for something else.
#[test]
fn nothing_is_reused_while_somebody_has_it() {
    struct Shared {
        user: Presence,
        slot_is_full: AtomicBool,
        object: UnsafeCell<usize>,
    }
    // SAFETY: `object` is used by who found it in the slot, or once nobody has it: that is
    // what is tested.
    unsafe impl Sync for Shared {}
    // SAFETY: as above.
    unsafe impl Send for Shared {}

    loom::model(|| {
        let shared = Arc::new(Shared {
            user: Presence::new(),
            slot_is_full: AtomicBool::new(true),
            object: UnsafeCell::new(1),
        });
        let user = {
            let shared = shared.clone();
            thread::spawn(move || {
                for _ in 0..2 {
                    shared.user.enter();
                    if shared.slot_is_full.load(Ordering::Relaxed) {
                        // SAFETY: found in the slot, so not reused until `leave`.
                        let found = shared.object.with(|object| unsafe { *object });
                        assert_eq!(found, 1);
                    }
                    shared.user.leave();
                }
            })
        };

        shared.slot_is_full.store(false, Ordering::Relaxed);
        Presence::wait([&shared.user].into_iter());
        // SAFETY: nobody finds it any more, and nobody has it.
        shared.object.with_mut(|object| unsafe { *object = 2 });
        user.join().unwrap();
    });
}
