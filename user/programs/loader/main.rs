//! The loader: makes the components that the supervisor runs run
//! (`interfaces/system/loader.capnp`). For each it builds a process from the component's
//! own memory (`user/lib/loader`), gives that what the supervisor says, and hands it over
//! to the supervisor, which knows nothing of processes or images.
//!
//! The root task starts it, beside the supervisor, which has it as its first instance: its
//! end is the supervisor's, as nothing could be started without it.
//!
//! Its threads (`worker`) each take one component after the other, so a large program
//! doesn't keep the others waiting.
//!
//! Its output goes to the debug console: it runs before the log.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod programs;
mod worker;

/// Generated from the component schema of `loader` (`loader.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod loader_capnp {
        include!(concat!(env!("OUT_DIR"), "/loader/loader_capnp.rs"));
    }
}

use alloc::boxed::Box;
use alloc::sync::Arc;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::loader_capnp::loader_bootstrap;
use sap_loader::{Parent, Slots};
use sap_process::{Startup, process_slot};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::threads::Threads;
use sap_rt::{account, startup};

use crate::programs::Programs;
use crate::worker::{Shared, Worker};

/// Where the heap grows, and where the stacks of the threads are.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
const STACKS: usize = 0x3c_0000_0000;
/// How large each of those is.
const STACK_PAGES: usize = 8;
/// The priority that all threads have, which the root task gave the first.
const PRIORITY: usize = 255;
/// Where the threads fill pages, one page each.
const SCRATCH: usize = 0x38_0000_0000;
const PAGE: usize = 4096;

/// How many threads load.
/// TODO: one for each core, once the kernel runs on several and says how many.
const WORKERS: usize = 2;

/// The loader's entry point: start the other threads, and be one.
#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the root task started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let bootstrap = read_bootstrap(startup);
    let import = |index| startup::import(startup, index).expect("loader: no such import");
    let programs = bootstrap.get_programs().and_then(Programs::read);
    let shared = Arc::new(Shared {
        programs: programs.expect("loader: its programs"),
        loading: import(bootstrap.get_loading()),
        signal: import(bootstrap.get_signal()),
        asid_pool: import(bootstrap.get_asid_pool()),
        timer_hz: startup.timer_hz,
        flags: startup.flags,
    });

    prepare_scratch(&shared);
    let worker = |number| Worker::new(shared.clone(), SCRATCH + number * PAGE);
    let mut threads = Threads::new(STACKS, STACK_PAGES, PRIORITY);
    for number in 1..WORKERS {
        let another = worker(number);
        let started = threads.start(Box::new(move || another.run()));
        started.expect("loader: a thread");
    }
    worker(0).run()
}

/// Its bootstrap message, read in place: it holds every program's image.
fn read_bootstrap(startup: &'static Startup) -> loader_bootstrap::Reader<'static> {
    let segment: &'static [&'static [u8]] = Box::leak(Box::new([startup::bootstrap(startup)]));
    let mut options = ReaderOptions::new();
    // Trusted, as it comes from the root task, and larger than capnp's default allows.
    options.traversal_limit_in_words(None);

    let message = Box::leak(Box::new(Reader::new(SegmentArray::new(segment), options)));
    message.get_root().expect("loader: bootstrap message")
}

/// Make the page tables for the scratch pages of all threads, which are side by side. They
/// must be the loader's own: any made of a component's memory would go with that.
fn prepare_scratch(shared: &Shared) {
    /// Enough for the tables of every level, and log2 of the memory for them.
    const TABLES: usize = 4;
    const TABLES_BITS: u8 = 14;

    let memory = slots::alloc_range(1 + TABLES).expect("loader: slots");
    let allocated = account::allocate(process_slot::ACCOUNT, TABLES_BITS, slot(memory));
    allocated.expect("loader: memory for page tables");
    let parent = Parent {
        untyped: memory,
        ..shared.parent(SCRATCH)
    };
    let mut tables = Slots {
        next: memory + 1,
        end: memory + 1 + TABLES,
    };
    let prepared = parent.prepare(&mut tables);
    prepared.expect("loader: page tables");
}
