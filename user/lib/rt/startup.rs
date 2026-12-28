//! What a process started by a parent receives: its startup record and
//! bootstrap message, and how it reports its end (the process ABI,
//! `sap_process`).

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sap_process::{BOOTSTRAP_OFFSET, Startup, parent, process_slot};
use sap_sys::abi::syscall::halt;
use sap_sys::address::mapped;

/// Whether a parent started this process: all but the root task's do, whose slots
/// are the kernel's to lay out.
static HAS_PARENT: AtomicBool = AtomicBool::new(false);

/// The priority that the parent gave this process's thread.
static PRIORITY: AtomicUsize = AtomicUsize::new(0);

/// The startup record at `address`, which the parent passed.
///
/// # Safety
///
/// `address` must be the first argument the parent started this process's
/// main thread with, and the page must stay mapped, as the loader leaves it.
pub unsafe fn record(address: usize) -> &'static Startup {
    HAS_PARENT.store(true, Ordering::Relaxed);
    // SAFETY: the parent mapped the record read-only at `address`, and nobody
    // writes it after the process starts.
    let startup = unsafe { &*mapped::<Startup>(address) };
    sap_channel::set_cpus(startup.cpus);
    PRIORITY.store(startup.priority, Ordering::Relaxed);
    startup
}

/// The priority that this process was started with (`Startup::priority`), once it has read
/// its `record`.
pub fn priority() -> usize {
    PRIORITY.load(Ordering::Relaxed)
}

/// The bootstrap message that follows the startup record in its pages, in the
/// flat Cap'n Proto encoding.
pub fn bootstrap(startup: &'static Startup) -> &'static [u8] {
    let record: *const Startup = startup;
    // SAFETY: the bootstrap message lies in the read-only pages the loader
    // mapped contiguously from the record's, `BOOTSTRAP_OFFSET` bytes in, and
    // the record, which the loader wrote, has its length.
    unsafe {
        let start = record.cast::<u8>().add(BOOTSTRAP_OFFSET);
        core::slice::from_raw_parts(start, startup.bootstrap_len)
    }
}

/// The slot holding import `index`, if the process has that many.
pub fn import(startup: &Startup, index: u32) -> Option<usize> {
    let slot = startup.imports.start.checked_add(index as usize)?;
    (slot < startup.imports.end).then_some(slot)
}

/// End the program after a panic: a process exits with `parent::PANICKED`, for its
/// parent to deal with; the root task stops the machine.
pub(crate) fn end_after_panic() -> ! {
    if HAS_PARENT.load(Ordering::Relaxed) {
        exit(parent::PANICKED);
    }
    crate::print::halt(halt::FAILURE)
}

/// Report exit with `code` (0 for success) to the parent, then stop. The
/// parent normally destroys the process when it hears; if nobody
/// listens, the thread suspends itself.
pub fn exit(code: usize) -> ! {
    let _ = sap_sys::endpoint::send(process_slot::PARENT, parent::EXIT, &[code as u64], &[]);
    loop {
        let _ = sap_sys::tcb::suspend(process_slot::TCB);
    }
}
