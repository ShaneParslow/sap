//! The end of the kernel's run: the machine is turned off, or starts again. What asks for
//! that is user mode, with the system call `DEBUG_HALT`; a kernel that can't go on turns the
//! machine off. How it is done is the architecture's (`crate::arch`).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::{arch, clock};

/// How long the console gets to send what it still has, before a restart would lose it:
/// ports keep up to 256 bytes, of which each takes 87 us at the usual 115200 bits a second.
const CONSOLE_MICROS: u64 = 25_000;

/// Whether the machine starts again where it would be turned off.
static RESTARTS_INSTEAD: AtomicBool = AtomicBool::new(false);

/// Have the machine start again wherever it would be turned off
/// (`crate::boot::BootInfo::restarts_instead`).
pub fn restart_instead() {
    RESTARTS_INSTEAD.store(true, Ordering::Relaxed);
}

/// Turn the machine off, and say whether that is because something failed, if there is
/// somebody to say it to. A machine that can't be turned off sleeps.
pub fn turn_off(failure: bool) -> ! {
    if RESTARTS_INSTEAD.load(Ordering::Relaxed) {
        clock::spin(CONSOLE_MICROS);
        arch::restart();
    }
    arch::power_off(failure);
    arch::halt()
}

/// Start the machine again, from its firmware on. One that can't do that sleeps.
pub fn restart() -> ! {
    clock::spin(CONSOLE_MICROS);
    arch::restart();
    crate::warn!("this machine can't be started again from here");
    arch::halt()
}
