//! The kernel's tests, run in place of the root task
//! (`SAP_ROOT=test-kernel cargo run`). With no supervisor, memory manager
//! or log underneath, a failure here is the kernel's: the program holds
//! everything the kernel hands out at boot and talks only to it.
//!
//! Tests are grouped by area, one module each, and run in the order
//! `sap_main` calls them. A failed test panics, which halts the machine
//! with a failure; reaching the end halts it with success.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod caps;
#[cfg(target_arch = "riscv64")]
mod cheri;
mod cpus;
mod cycles;
mod deletion;
mod devices;
mod endpoints;
mod faults;
mod hostile;
mod latency;
mod memory;
mod notifications;
mod random;
mod support;
mod teardown;
mod threads;
mod timers;
mod transfer;

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::syscall::halt;
use sap_rt::address::mapped;
use sap_rt::println;

#[unsafe(no_mangle)]
fn sap_main(boot_info: usize, _: usize, _: usize) -> ! {
    // SAFETY: the kernel passes the address of the read-only boot-info page.
    let info = unsafe { &*mapped::<BootInfo>(boot_info) };

    caps::cnode_operations(info);
    caps::put_only(info);
    caps::copies_in_use(info);
    caps::retype(info);
    caps::retype_nested(info);
    caps::deep_delete(info);
    memory::mapping(info);
    memory::reuse(info);
    memory::uncached(info);
    devices::registers(info);
    devices::interrupts(info);
    threads::scheduling(info);
    notifications::signalling(info);
    notifications::last_holder(info);
    timers::deadlines(info);
    timers::revocation(info);
    timers::many(info);
    timers::turns(info);
    endpoints::calls(info);
    transfer::capabilities(info);
    transfer::recognising(info);
    faults::delivery(info);
    #[cfg(target_arch = "riscv64")]
    cheri::registers(info);
    cpus::several(info);
    hostile::arguments(info);
    teardown::every_state(info);
    random::operations(info);
    latency::calls(info);
    latency::preemption(info);
    latency::reset_preemption(info);
    deletion::deletions(info);
    cycles::reclaimed(info);

    println!("all kernel tests passed");
    sap_rt::print::halt(halt::SUCCESS)
}
