//! The runtime for sap user programs: the entry point, text output (to the
//! log, or the kernel's debug console), the panic handler, a slot
//! allocator, locks, and (with the `heap` feature, on by default) a heap
//! for `alloc`; calls on memory accounts (`account`); addresses to map things at
//! (`addresses`), and mapping frames (`mapping`); channels to servers and clients
//! (`channels`); timers (`timers`); being asked to finish (`parent`); threads, and
//! queues between them (`threads`, `queue`); small kernel objects (`objects`). A
//! program provides `sap_main`, and starts the runtime with
//! `runtime::start` before it uses slots, locks or the heap.
//!
//! The system-call wrappers are `sap-sys`, re-exported here. Rings and the
//! loader are crates of their own (`sap-channel`, `sap-loader`).
//!
//! Every thread starts with its stack pointer at the top of its stack, its thread
//! pointer at its IPC buffer, and up to three arguments, where a function has its first
//! ones. For the root task, the first is the address of the kernel's boot-info page; for a
//! process started by a parent, it is the address of its startup record
//! (`startup::record`).

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

#[cfg(feature = "heap")]
extern crate alloc;

pub mod account;
#[cfg(feature = "heap")]
pub mod addresses;
mod arch;
#[cfg(feature = "heap")]
pub mod channels;
#[cfg(feature = "heap")]
pub mod heap;
pub mod mapping;
#[cfg(feature = "heap")]
pub mod objects;
pub mod parent;
pub mod print;
#[cfg(feature = "heap")]
pub mod queue;
pub mod runtime;
pub mod slots;
pub mod startup;
pub mod sync;
#[cfg(feature = "heap")]
pub mod threads;
pub mod timers;

pub use sap_sys::{
    abi, address, cnode, endpoint, interrupt, notification, sys, tcb, timer, untyped, vspace,
};
pub use startup::exit;

use core::panic::PanicInfo;

unsafe extern "Rust" {
    /// The program's entry point, with the thread's three start arguments.
    fn sap_main(first: usize, second: usize, third: usize) -> !;
}

#[unsafe(no_mangle)]
extern "C" fn sap_start(first: usize, second: usize, third: usize) -> ! {
    // SAFETY: the program defines sap_main.
    unsafe { sap_main(first, second, third) }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    println!("panic: {info}");
    startup::end_after_panic()
}
