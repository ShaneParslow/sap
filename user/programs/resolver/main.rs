//! The resolver: decides, at runtime, what serves what. From the programs
//! it knows (each with its manifest: what its bootstrap struct declares,
//! `interfaces/system/component.capnp`) and a request naming the components
//! wanted, it finds a provider for every import a component declares by
//! interface: an export the request binds it to by hand, an instance
//! already planned that exports it, or else the one program that does,
//! which it plans too, so dependencies pull themselves in. A component's
//! arguments it only passes on from the request. It builds each
//! component's bootstrap (the request's settings, the import indices,
//! program hashes) and adds the components to a composition
//! (`Compositions`), which checks every route against its own authority:
//! the resolver holds none of it.
//!
//! At boot it resolves the boot request (its bootstrap message) into its
//! supervisor's own composition and enacts it. Then it serves `Resolver`
//! (`interfaces/system/resolver.capnp`): the same for a request and a
//! composition its caller passes, left for the caller to enact.
//!
//! `plan` decides what runs and what serves what, from the programs in
//! `catalog`; `bootstrap` builds each component's bootstrap message, and
//! `composition` adds it to the composition. This file ties them together,
//! and has the program's start and its service.
//!
//! Its output goes to the debug console: it runs before the log.
//! TODO: a catalog to read programs from (the store) rather than
//! its bootstrap message; choose among several providers by policy, not
//! refuse; bind to exports within its caller's reach, not only those named
//! by hand (design/processes.md in sap-docs).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod bootstrap;
mod catalog;
mod composition;
mod plan;

/// Generated from the component schemas of `resolver`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod resolver_capnp {
        include!(concat!(env!("OUT_DIR"), "/resolver/resolver_capnp.rs"));
    }
}

use alloc::string::String;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::resolver_capnp::resolver_bootstrap;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::resolver_capnp::{Status, catalog_entry, request};
use sap_interfaces::{methods, words};
use sap_process::process_slot;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::cnode::SlotRef;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::{account, endpoint, println, slots, startup, untyped};

use crate::catalog::name_of;
use crate::plan::{Planned, Route};

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

/// The most words the resolver reads of its own bootstrap message, which
/// holds every program's manifest: more than capnp's default allows.
const BOOTSTRAP_LIMIT: usize = 1 << 20;

/// Why a request can't be met: what to answer, and why, for the console.
struct Refused(Status, String);

fn refused(status: Status, why: impl Into<String>) -> Refused {
    Refused(status, why.into())
}

/// The text of a message's field, if it can be read.
fn text(field: capnp::Result<capnp::text::Reader<'_>>) -> Option<&str> {
    field.ok().and_then(|text| text.to_str().ok())
}

/// The resolver's entry point: resolve and start the boot request, then
/// serve `Resolver`.
#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode: process_slot::CNODE,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    // The bootstrap message, copied to the heap: aligned words to read.
    let bootstrap = bootstrap::to_words(startup::bootstrap(startup));
    let segment = [sap_ring::as_bytes(&bootstrap)];
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(Some(BOOTSTRAP_LIMIT));
    let reader = Reader::new(SegmentArray::new(&segment), options);
    let bootstrap = reader
        .get_root::<resolver_bootstrap::Reader>()
        .expect("resolver: bootstrap message");

    let compositions = startup::import(startup, bootstrap.get_compositions())
        .expect("resolver: no compositions import");
    let endpoint =
        startup::import(startup, bootstrap.get_endpoint()).expect("resolver: no endpoint import");
    let programs: Vec<catalog_entry::Reader> = bootstrap
        .get_programs()
        .expect("resolver: programs")
        .iter()
        .collect();

    // The boot request, into the supervisor's own composition, started.
    let request = bootstrap.get_request().expect("resolver: request");
    if let Err(Refused(_, why)) = resolve(&programs, request, compositions) {
        panic!("resolver: the boot request: {why}");
    }
    composition::enact(compositions);

    serve(endpoint, &programs)
}

/// Plan what `request` wants and add it all to `compositions`.
fn resolve(
    programs: &[catalog_entry::Reader],
    request: request::Reader,
    compositions: usize,
) -> Result<(), Refused> {
    let wanted = request
        .get_components()
        .map_err(|_| refused(Status::BadRequest, "malformed: components"))?;
    let planned = plan::plan(programs, wanted)?;

    // Every bootstrap first: nothing is added unless all of them can be.
    let bootstraps = planned
        .iter()
        .map(|component| bootstrap::build(component, programs))
        .collect::<Result<Vec<_>, _>>()?;

    for (index, bootstrap) in bootstraps.iter().enumerate() {
        report(&planned, index);
        composition::add(compositions, &planned, index, bootstrap)?;
    }
    Ok(())
}

/// Print `planned[index]`, and the components it serves.
fn report(planned: &[Planned], index: usize) {
    let component = &planned[index];
    let name = &component.name;
    let program = name_of(component.program);

    let is_client = |other: &&Planned| {
        let to_this =
            |route: &Route| matches!(route, Route::Export { provider, .. } if *provider == index);
        other.routes.iter().any(to_this)
    };
    let clients: Vec<&str> = planned
        .iter()
        .filter(is_client)
        .map(|client| client.name.as_str())
        .collect();

    if clients.is_empty() {
        println!("resolver: {name} ({program})");
    } else {
        let clients = clients.join(", ");
        println!("resolver: {name} ({program}), serving {clients}");
    }
}

/// Serve `Resolver` on the endpoint in slot `endpoint_cap`, forever.
fn serve(endpoint_cap: usize, programs: &[catalog_entry::Reader]) -> ! {
    let reply = new_reply();
    // Where the capability a call passes arrives.
    let window = slots::alloc().expect("resolver: a slot");

    let mut words = [0usize; MAX_MESSAGE_LENGTH];
    loop {
        endpoint::set_receive_window(process_slot::CNODE, window, 1);
        let message = endpoint::recv(endpoint_cap, reply, &mut words).expect("resolver: receive");
        let words = &words[..message.info.length()];

        let is_resolve = message.info.label() == methods::resolver::RESOLVE;
        let result = if is_resolve && message.info.extra_caps() == 1 {
            resolve_call(programs, words, window)
        } else {
            let why = "not a resolve call with one capability";
            Err(refused(Status::BadRequest, why))
        };

        let status = match result {
            Ok(()) => Status::Ok,
            Err(Refused(status, why)) => {
                println!("resolver: refused a request: {why}");
                status
            }
        };
        let _ = endpoint::reply(reply, status as usize, &[], &[]);
        let _ = SlotRef::new(process_slot::CNODE, window).delete();
    }
}

/// Handle a `Resolver.resolve` call: `words` is its message, and
/// `compositions` the slot of the capability it passed.
fn resolve_call(
    programs: &[catalog_entry::Reader],
    words: &[usize],
    compositions: usize,
) -> Result<(), Refused> {
    if !composition::is_one(compositions) {
        let why = "what it passed isn't a composition of this supervisor's";
        return Err(refused(Status::BadRequest, why));
    }

    let segment = [words::bytes(words)];
    let reader = words::reader(&segment);
    let request = reader
        .get_root::<resolve_params::Reader>()
        .and_then(|params| params.get_request())
        .map_err(|_| refused(Status::BadRequest, "malformed: the request"))?;
    resolve(programs, request, compositions)
}

/// A new reply object, to answer calls through, from a page of the
/// resolver's account.
fn new_reply() -> usize {
    let page = slots::alloc().expect("resolver: a slot");
    account::allocate(process_slot::ACCOUNT, 12, process_slot::CNODE, page)
        .expect("resolver: a page of its account");

    let reply = slots::alloc().expect("resolver: a slot");
    // Depth 0 names the CNode itself as the destination.
    let cnode = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    untyped::retype(page, object::REPLY, 0, cnode, reply, 1).expect("resolver: reply object");
    reply
}
