//! The supervisor: starts the components of a composition
//! (`interfaces/system/supervisor.capnp`), gives each the capabilities its
//! description routes to it, enforces its limits, and restarts or ends it
//! when it fails. It is an ordinary process: what it runs, the programs it
//! can start and what it holds come from whoever starts it (its bootstrap
//! message, `supervisor.capnp`), and the memory it gives out is its own
//! account's. The root task starts the one that runs the system.
//!
//! Terms, and where each is:
//!
//! - A *component* is a description: a program (`programs`), its limits, and
//!   where its imports come from (`message` reads and keeps them). An
//!   *instance* is one running (`instance`: starting, restarting, ending),
//!   its process built by `launch` from its `memory`. What the supervisor
//!   itself needs to run it is its `overhead`, on an account of its own.
//! - A component's *exports* are what it serves, on one endpoint that the
//!   supervisor owns, and their *clients* the components given capabilities
//!   to them (`exports`). A client may ask for a *channel* to its server
//!   (`channels`).
//! - The supervisor's own composition is the one in its bootstrap message.
//!   Components join it at runtime through the `Compositions` interface
//!   (`compose`), which the resolver uses. When it ends, the supervisor
//!   exits.
//! - A *runtime composition* is one a component starts, and pays for
//!   (`composed`), through the Supervisor interface (`api`).
//!
//! Every capability the supervisor gives out to itself names its one
//! endpoint, told apart by badge (`supervisor::Supervisor::handle`). It keeps
//! the original of each and hands out copies, so revoking the original cuts
//! off every holder before the index in its badge is used again.
//!
//! Its output goes to the debug console: it runs before the log.
//! TODO: lazy start (design/processes.md in sap-docs).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod api;
mod channels;
mod compose;
mod composed;
mod exports;
mod instance;
mod launch;
mod memory;
mod message;
mod objects;
mod overhead;
mod programs;
mod supervisor;

/// Generated from the component schema of `supervisor` (`supervisor.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod supervisor_capnp {
        include!(concat!(env!("OUT_DIR"), "/supervisor/supervisor_capnp.rs"));
    }
}

use alloc::boxed::Box;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::supervisor_capnp::supervisor_bootstrap;
use sap_interfaces::supervisor_capnp::Status;
use sap_loader::Parent;
use sap_process::{Startup, process_slot};
use sap_rt::abi::message::{MAX_EXTRA_CAPS, MAX_MESSAGE_LENGTH};
use sap_rt::abi::object;
use sap_rt::abi::syscall::recv_source;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::{account, endpoint, println, startup, tcb, timer};

use crate::objects::{new_object, new_slot, slot};
use crate::programs::Programs;
use crate::supervisor::{Answer, Supervisor};

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
/// Where the loader fills pages for the processes the supervisor starts.
const SCRATCH: usize = 0x38_0000_0000;
/// log2 of the untyped memory the supervisor's own objects are made from:
/// its endpoint, its timer with a notification, and reply objects.
const OBJECTS_BITS: u8 = 12;

/// The supervisor's entry point: start its composition, then serve its
/// instances until the composition ends.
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

    let bootstrap = read_bootstrap(startup);
    let asid_pool = startup::import(startup, bootstrap.get_asid_pool())
        .expect("supervisor: no ASID pool import");

    let objects = new_slot().expect("supervisor: a slot");
    account::allocate(process_slot::ACCOUNT, OBJECTS_BITS, slot(objects))
        .expect("supervisor: memory for its objects");
    let endpoint = new_object(objects, object::ENDPOINT, 0).expect("supervisor: its endpoint");

    let timer = new_timer(objects);

    let list = bootstrap.get_programs().expect("supervisor: its programs");
    let programs = Programs::read(list).expect("supervisor: its programs");
    let parent = Parent {
        cnode: process_slot::CNODE,
        vspace: process_slot::VSPACE,
        asid_pool,
        authority: process_slot::TCB,
        untyped: objects,
        scratch: SCRATCH,
        timer_hz: startup.timer_hz,
        flags: startup.flags,
    };

    let mut supervisor = Supervisor::new(endpoint, timer, parent, programs);
    supervisor.hold("asidPool", asid_pool);
    let memory_status = startup::import(startup, bootstrap.get_memory_status())
        .expect("supervisor: no memory status import");
    supervisor.hold("memoryStatus", memory_status);
    let machine =
        startup::import(startup, bootstrap.get_machine()).expect("supervisor: no machine import");
    supervisor.hold("machine", machine);
    let compositions = supervisor
        .compositions()
        .expect("supervisor: its compositions");
    supervisor.hold("compositions", compositions);
    grant(&mut supervisor, bootstrap).expect("supervisor: its grants");

    let composition = bootstrap
        .get_composition()
        .expect("supervisor: its composition");
    supervisor
        .enact(composition)
        .expect("supervisor: enact its composition");
    serve(supervisor, endpoint)
}

/// A timer from the untyped memory `objects`, whose signals this thread hears of
/// while it receives.
fn new_timer(objects: usize) -> usize {
    let notification = new_object(objects, object::NOTIFICATION, 0);
    let notification = notification.expect("supervisor: its notification");
    let bound = tcb::bind_notification(process_slot::TCB, notification);
    bound.expect("supervisor: bind its notification");

    let timer = new_object(objects, object::TIMER, 0).expect("supervisor: its timer");
    let set = timer::set_notification(timer, notification);
    set.expect("supervisor: its timer's notification");
    timer
}

/// The supervisor's bootstrap message, read in place: it holds every
/// program's image.
fn read_bootstrap(startup: &'static Startup) -> supervisor_bootstrap::Reader<'static> {
    let segment: &'static [&'static [u8]] = Box::leak(Box::new([startup::bootstrap(startup)]));
    let mut options = ReaderOptions::new();
    // Trusted, as it comes from whoever started the supervisor, and larger
    // than capnp's default allows.
    options.traversal_limit_in_words(None);

    let message = Box::leak(Box::new(Reader::new(SegmentArray::new(segment), options)));
    message.get_root().expect("supervisor: bootstrap message")
}

/// Give `supervisor` the grants in `bootstrap`.
fn grant(
    supervisor: &mut Supervisor,
    bootstrap: supervisor_bootstrap::Reader,
) -> Result<(), capnp::Error> {
    for grant in bootstrap.get_grants()? {
        let component = grant.get_component()?.to_str()?;
        let held = grant.get_held()?.to_str()?;
        supervisor.grant(component, held);
    }
    Ok(())
}

/// Receive on `endpoint` and answer, forever: the instances report their
/// exits and faults there, and call the interfaces the supervisor serves. Its
/// timer says when to start again those that failed.
fn serve(mut supervisor: Supervisor, endpoint: usize) -> ! {
    let mut reply = supervisor.fresh_reply();
    let mut words = [0usize; MAX_MESSAGE_LENGTH];
    loop {
        endpoint::set_receive_window(slot(supervisor.window), MAX_EXTRA_CAPS);
        let message = endpoint::recv(endpoint, reply, &mut words).expect("supervisor: receive");
        if message.source == recv_source::NOTIFICATION {
            supervisor.start_paused();
            continue;
        }
        let badge = message.badge;
        let label = message.info.label();
        let words = &words[..message.info.length()];

        match supervisor.handle(badge, label, words, message.info.extra_caps(), reply) {
            Some(Answer::Reply(label, words, caps)) => {
                let _ = endpoint::reply(reply, label, &words, &caps);
                // Those the caller had no room for go.
                for give in caps.iter().filter(|give| give.moved) {
                    let _ = slot(give.cptr).delete();
                }
            }
            Some(Answer::Later) => reply = supervisor.fresh_reply(),
            Some(Answer::Nothing) => {}
            None => {
                println!("supervisor: ignored a message with badge {badge:#x}, label {label}");
                let _ = endpoint::reply(reply, Status::BadRequest as usize, &[], &[]);
            }
        }
        supervisor.clear_window();
    }
}
