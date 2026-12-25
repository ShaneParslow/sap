//! The resolver: decides, at runtime, what serves what. From the programs
//! it knows (each with its manifest: what its bootstrap struct declares,
//! `interfaces/system/component.capnp`) and a request naming the components
//! wanted, it finds a provider for every import a component declares by
//! interface: an export the request binds it to by hand, an instance
//! already planned that exports it, or else the one program that does,
//! which it plans too, so dependencies pull themselves in. A component's
//! arguments it only passes on from the request. It builds each
//! component's bootstrap (the request's settings, the import indices,
//! images' hashes) and adds the components to a composition
//! (`Compositions`), which checks every route against its own authority:
//! the resolver holds none of it.
//!
//! The programs are those that came with the boot image, which its bootstrap message lists,
//! and those a call brings: it reads no catalog itself, and so waits for nobody.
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
//! TODO: choose among several providers by policy, not refuse; bind to exports
//! within its caller's reach, not only those named by hand (design/processes.md
//! in sap-docs).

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
use sap_interfaces::resolver_capnp::request;
use sap_interfaces::resolver_capnp::resolver::{resolve_params, resolve_results};
use sap_interfaces::rpc::resolver;
use sap_process::process_slot;
use sap_rpc::{Exception, Gives, Kind, Listener, MAX_CAPABILITIES, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::channels::Acceptor;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::slot;
use sap_rt::{account, println, slots, startup, untyped};

use crate::catalog::Programs;
use crate::composition::{Composition, Supervisor};
use crate::plan::{Planned, Route};

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

/// Where the channels of its clients are mapped, and how many objects each may use on one:
/// there is only `Resolver`.
const CHANNELS: usize = 0x31_0000_0000;
const OBJECTS: usize = 1;

/// The most words the resolver reads of its own bootstrap message, which
/// holds every program's manifest: more than capnp's default allows.
const BOOTSTRAP_LIMIT: usize = 1 << 20;

/// The most bytes of bootstrap messages it makes for one request: they are in its own
/// memory, and not much of a request can ask for a lot of them.
/// TODO: in memory of whoever asks.
const MOST_BOOTSTRAPS: usize = 512 << 10;

/// Why a request can't be met: what to answer, and why, for the console.
struct Refused {
    kind: Kind,
    why: String,
}

/// Refuse a request that is wrong, because of `why`.
fn refused(why: impl Into<String>) -> Refused {
    Refused {
        kind: Kind::Failed,
        why: why.into(),
    }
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
        cnode_radix: startup.cnode_radix,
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
    let manifests = bootstrap.get_programs().expect("resolver: programs");
    let programs = Programs::boot(manifests);

    // The boot request, into the supervisor's own composition, started.
    let request = bootstrap.get_request().expect("resolver: request");
    let mut supervisor = Supervisor::new(compositions);
    let resolved = resolve(&programs, request, &mut supervisor, compositions);
    if let Err(Refused { why, .. }) = resolved.and_then(|mut composition| composition.enact()) {
        panic!("resolver: the boot request: {why}");
    }

    let service = Service {
        programs,
        supervisor,
    };
    serve(endpoint, service)
}

/// Plan what `request` wants and add it all to the composition of `supervisor`'s that the
/// capability `compositions` is to.
fn resolve<'s>(
    programs: &Programs,
    request: request::Reader,
    supervisor: &'s mut Supervisor,
    compositions: usize,
) -> Result<Composition<'s>, Refused> {
    let mut composition = supervisor.composition(compositions)?;
    let wanted = request
        .get_components()
        .map_err(|_| refused("malformed: components"))?;
    let planned = plan::plan(programs, wanted)?;

    // Every bootstrap first: nothing is added unless all of them can be.
    let mut bootstraps = Vec::new();
    let mut size = 0;
    for component in &planned {
        let bootstrap = bootstrap::build(component, programs)?;
        size += bootstrap.len();
        if size > MOST_BOOTSTRAPS {
            return Err(refused("more than the resolver has memory for"));
        }
        bootstraps.push(bootstrap);
    }

    for (index, bootstrap) in bootstraps.iter().enumerate() {
        report(&planned, index);
        composition.add(&planned, index, bootstrap)?;
    }
    Ok(composition)
}

/// Print `planned[index]`, and the components it serves.
fn report(planned: &[Planned], index: usize) {
    let component = &planned[index];
    let name = &component.name;
    let program = component.program.name;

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

/// `Resolver`, as every client has it.
struct Service<'a> {
    /// Those that came with the boot image.
    programs: Programs<'a>,
    supervisor: Supervisor,
}

impl resolver::Server for Service<'_> {
    fn resolve(
        &mut self,
        request: &Request<'_>,
        params: resolve_params::Reader<'_>,
        _: resolve_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let passed = params.compositions_slot(&request.capabilities());
        let compositions = passed.ok_or_else(|| Exception::failed("no composition"))?;
        let wanted = params.get_request()?;
        let programs = self.programs.with(params.get_programs()?);
        let resolved = programs.and_then(|programs| {
            resolve(&programs, wanted, &mut self.supervisor, compositions).map(drop)
        });
        resolved.map_err(|Refused { kind, why }| {
            println!("resolver: refused a request: {why}");
            Exception::new(kind, &why)
        })
    }
}

/// Serve `Resolver` on `endpoint`, forever.
fn serve(endpoint: usize, mut service: Service) -> ! {
    let window = Window {
        space: process_slot::CNODE,
        first: slots::alloc_range(MAX_CAPABILITIES).expect("resolver: slots"),
        count: MAX_CAPABILITIES,
    };
    let listener = Listener {
        endpoint,
        reply: new_reply(),
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        window,
    };
    let mut channels = Acceptor::new(CHANNELS, OBJECTS);
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut channels, &mut answer, |request, answer| {
        resolver::serve(&mut service, request, answer)
    });
    panic!("resolver: receive: {error:?}");
}

/// A new reply object, to answer calls through, from a page of the
/// resolver's account.
fn new_reply() -> usize {
    let page = slots::alloc().expect("resolver: a slot");
    account::allocate(process_slot::ACCOUNT, 12, slot(page))
        .expect("resolver: a page of its account");

    let reply = slots::alloc().expect("resolver: a slot");
    untyped::retype(page, object::REPLY, 0, slot(reply), 1).expect("resolver: reply object");
    reply
}
