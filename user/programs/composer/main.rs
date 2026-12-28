//! A demo of composing at runtime: makes a composition of its own through
//! its supervisor (`Supervisor.compose`), has the resolver fill it from
//! the request in its settings (`Resolver.resolve`), starts it, waits for
//! it to end, and exits as it ended: 0 if it ended with an exit of 0,
//! else 1.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `composer`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod composer_capnp {
        include!(concat!(env!("OUT_DIR"), "/composer/composer_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::composer_capnp::composer_bootstrap;
use sap_interfaces::rpc::{compositions, instance, resolver, supervisor};
use sap_interfaces::supervisor_capnp::end;
use sap_process::process_slot;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::{print, println, startup};

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<composer_bootstrap::Reader>()
        .expect("composer: bootstrap message");
    let import = |index: u32| startup::import(startup, index).expect("composer: no such import");
    print::set_log(import(bootstrap.get_log()));
    let (supervisor_cap, resolver_cap) = (
        import(bootstrap.get_supervisor()),
        import(bootstrap.get_resolver()),
    );

    // A composition of its own, which its account pays for: a capability to add
    // to it, and its handle.
    let mut supervisor = supervisor::Client(Object {
        capability: supervisor_cap,
        window: Window {
            space: process_slot::CNODE,
            first: startup.free.start,
            count: 2,
        },
    });
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let composed = supervisor.compose(&mut words, |_, _| ());
    let composed = composed.expect("composer: compose");
    let results = composed.get().expect("composer: compose's results");
    let capabilities = composed.capabilities();
    let compositions_cap = results.compositions_slot(&capabilities);
    let compositions_cap = compositions_cap.expect("composer: a composition");
    let handle = results.instance_slot(&capabilities);
    let handle = handle.expect("composer: its handle");

    // The resolver fills it from the request.
    let request = bootstrap.get_request().expect("composer: a request");
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let resolved =
        resolver::Client(Object::new(resolver_cap)).resolve(&mut words, |mut params, gives| {
            params.give_compositions(gives, Give::copy(compositions_cap));
            let set = params.set_request(request);
            set.expect("composer: a request that can be read");
        });
    resolved.expect("composer: resolve");

    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut compositions = compositions::Client(Object::new(compositions_cap));
    let enacted = compositions.enact(&mut words, |_, _| ());
    enacted.expect("composer: start the composition");
    println!("started its composition; waiting for it to end");

    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut instance = instance::Client(Object::new(handle));
    let ended = instance.wait(&mut words, |_, _| ());
    let ended = ended.expect("composer: wait");
    let end = ended.get().map(|results| results.get_end());
    let end = end.expect("composer: wait's results");
    let code = match end.expect("composer: how it ended").which() {
        Ok(end::Exited(code)) => {
            println!("its composition ended: exited with {code}");
            code
        }
        Ok(end::Faulted(label)) => {
            println!("its composition ended: faulted ({label})");
            1
        }
        Ok(end::NotStarted(_)) => {
            println!("its composition ended: a program couldn't be started");
            1
        }
        _ => {
            println!("its composition ended: stopped");
            1
        }
    };
    sap_rt::exit(if code == 0 { 0 } else { 1 })
}
