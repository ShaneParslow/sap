//! A test program that takes an argument: it calls the `Restartable`
//! service it was given (`interfaces/test/restartable.capnp`) once, and
//! exits with the service's count of the calls it has answered.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `probe`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod probe_capnp {
        include!(concat!(env!("OUT_DIR"), "/probe/probe_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::probe_capnp::probe_bootstrap;
use sap_interfaces::methods::restartable;
use sap_interfaces::restartable_capnp::restartable::count_results;
use sap_interfaces::words;
use sap_rt::{endpoint, startup};

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<probe_bootstrap::Reader>()
        .expect("probe: bootstrap message");
    let service =
        startup::import(startup, bootstrap.get_service()).expect("probe: no service import");

    let mut out = [0usize; 4];
    let reply = endpoint::call(service, restartable::COUNT, &[], &[], &mut out)
        .expect("probe: call the service");
    assert_eq!(reply.info.label(), 0, "probe: the service refused");

    let segment = [words::bytes(&out[..reply.info.length()])];
    let message = words::reader(&segment);
    let calls = message
        .get_root::<count_results::Reader>()
        .expect("probe: the results")
        .get_calls();
    sap_rt::exit(calls as usize)
}
