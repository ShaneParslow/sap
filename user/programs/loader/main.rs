//! The loader: makes the components that the supervisor runs run
//! (`interfaces/system/loader.capnp`). For each it builds a process from the component's
//! own memory (`user/lib/loader`), gives that what the supervisor says, and hands it over
//! to the supervisor, which knows nothing of processes or images.
//!
//! The root task starts it, beside the supervisor, which has it as its first instance: its
//! end is the supervisor's, as nothing could be started without it.
//!
//! Its threads (`worker`, `pool`) each take one component after the other, so a large
//! program, or one whose image comes from a slow source (`source`), doesn't keep the
//! others waiting.
//!
//! Its output goes to the debug console: it runs before the log.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod pool;
mod programs;
mod source;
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
use sap_process::Startup;
use sap_rt::runtime::{self, Resources};
use sap_rt::startup;
use sap_rt::sync::Mutex;

use crate::pool::Pool;
use crate::programs::Programs;
use crate::worker::Shared;

/// The loader's entry point: start the other threads, and be one.
#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the root task started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let bootstrap = read_bootstrap(startup);
    let import = |index| startup::import(startup, index).expect("loader: no such import");
    let programs = bootstrap.get_programs().and_then(Programs::read);
    let shared = Arc::new(Shared {
        programs: programs.expect("loader: its programs"),
        loading: import(bootstrap.get_loading()),
        signal: import(bootstrap.get_signal()),
        asid_pool: import(bootstrap.get_asid_pool()),
        user_end: startup.user_end,
        timer_hz: startup.timer_hz,
        cpus: startup.cpus,
        flags: startup.flags,
        pool: Mutex::new(Pool::new()),
    });

    pool::start(&shared).run()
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
