//! What the kernel needs to run on several CPUs at once, as far as it depends on nothing
//! but memory: a fair lock (`Lock`), copying something out while it may be written
//! (`Sequence`), and waiting until no CPU still uses what it found earlier (`Presence`).
//! How the kernel uses them is in design/multicore.md in sap-docs.
//!
//! These depend on the order in which one CPU sees another's writes, where a mistake shows
//! rarely, and never in QEMU on a PC. So they are a crate of their own that also builds
//! for the host, where `loom` runs the tests in every order the memory model allows:
//! `RUSTFLAGS="--cfg loom" cargo test --release -p sap-sync --target
//! x86_64-unknown-linux-gnu`.
//!
//! The kernel runs with interrupts disabled, so nothing here is interrupted by something
//! that uses it on the same CPU.

#![cfg_attr(not(test), no_std)]

mod lock;
mod presence;
mod sequence;
#[cfg(all(test, loom))]
mod tests;

pub use lock::Lock;
pub use presence::Presence;
pub use sequence::Sequence;

/// The atomics, and how to pass the time in a loop that waits for another CPU: the
/// hardware's, or `loom`'s.
mod hardware {
    #[cfg(not(all(test, loom)))]
    pub use core::hint::spin_loop;
    #[cfg(not(all(test, loom)))]
    pub use core::sync::atomic::{AtomicU32, AtomicUsize, fence};

    #[cfg(all(test, loom))]
    pub use loom::sync::atomic::{AtomicU32, AtomicUsize, fence};
    #[cfg(all(test, loom))]
    pub use loom::thread::yield_now as spin_loop;
}

#[cfg(all(test, not(loom)))]
#[test]
fn a_lock_goes_on_after_its_last_number() {
    let lock = Lock::new();
    for _ in 0..70_000 {
        lock.lock(|| panic!("nobody has it"));
        assert!(lock.is_taken() && !lock.is_wanted());
        lock.unlock();
        assert!(!lock.is_taken());
    }
}

/// Make a function `const`, which `loom`'s atomics can't be made in.
macro_rules! const_unless_loom {
    ($(#[$doc:meta])* pub const fn $name:ident($($arguments:tt)*) -> Self $body:block) => {
        #[cfg(not(all(test, loom)))]
        $(#[$doc])*
        pub const fn $name($($arguments)*) -> Self $body

        #[cfg(all(test, loom))]
        $(#[$doc])*
        pub fn $name($($arguments)*) -> Self $body
    };
}
use const_unless_loom;
