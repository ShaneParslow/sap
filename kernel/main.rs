#![no_std]
#![no_main]

mod arch;
#[cfg(feature = "audit")]
mod audit;
mod boot;
mod cap;
mod clock;
mod console;
mod cpu;
mod cspace;
mod devicetree;
mod endpoint;
mod fault;
mod interrupt;
mod invocation;
mod lock;
mod log;
mod mm;
mod notification;
mod paging;
mod power;
mod preempt;
mod root_task;
mod sched;
mod slots;
mod syscall;
mod thread;
mod timer;
mod untyped;
mod vspace;

use core::panic::PanicInfo;

use boot::BootInfo;
use mm::BootAllocator;

/// The architecture-neutral kernel, entered by the architecture code once
/// traps, paging and the timer are set up. `alloc` holds the memory not
/// used by the kernel itself.
pub fn kmain(boot: BootInfo, mut alloc: BootAllocator) -> ! {
    info!("sap: sapabilities online");
    boot.log();
    if boot.restarts_instead {
        power::restart_instead();
    }
    mm::log_free(alloc.free());
    clock::start(TICK_HZ);
    boot_checks();
    info!("boot checks passed");

    cpu::start_others(&boot, &mut alloc);
    interrupt::init(&mut alloc);
    #[cfg(feature = "audit")]
    audit::ledger::init(&mut alloc);

    root_task::start(&boot, alloc);
    sched::run()
}

/// Timer interrupts per second; the scheduler's time slices are counted in
/// these ticks.
const TICK_HZ: u64 = 100;

/// Exercise what exists so far, so `cargo run` shows it working.
fn boot_checks() {
    arch::trap::breakpoint();
    info!("trap: breakpoint handled and returned");

    let first = clock::ticks();
    let start = clock::now();
    while clock::ticks() < first + 10 {
        arch::idle_once();
    }
    let elapsed_us = clock::to_micros(clock::now() - start);
    info!("timer: 10 ticks at {TICK_HZ} Hz in {elapsed_us} us");
}

/// TODO: print a backtrace in debug builds by walking frame pointers (needs
/// `-C force-frame-pointers=yes`). Panics abort; there is no unwinding.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    if cpu::panicked() {
        error!("panic: {info}");
    }
    power::turn_off(true)
}
