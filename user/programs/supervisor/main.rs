//! The supervisor: starts the components of a composition
//! (`interfaces/system/supervisor.capnp`), gives each the capabilities its
//! description routes to it, enforces its limits, and restarts or ends it
//! when it fails. It is an ordinary process: what it runs and what it
//! holds come from whoever starts it (its bootstrap
//! message, `supervisor.capnp`), and the memory it gives out is its own
//! account's. The root task starts the one that runs the system, and with it the loader,
//! which makes components run: the supervisor knows nothing of processes or images.
//!
//! Terms, and where each is:
//!
//! - A *component* is a description: a program, its limits, and where its
//!   imports come from (`message` reads and keeps them). An *instance* is one
//!   running (`instance`: starting, restarting, ending) in its `memory`. What it
//!   is given is put together by `launch`, and the loader makes it run (`loads`).
//!   What the supervisor itself needs for it is its `overhead`, on an account of
//!   its own.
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
//! endpoint, told apart by badge (`serve`). It keeps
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
mod finish;
mod instance;
mod launch;
mod loads;
mod memory;
mod message;
mod objects;
mod overhead;
mod power;
mod serve;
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
use sap_channel::signal;
use sap_process::{Startup, process_slot};
use sap_rpc::{Listener, MAX_CAPABILITIES, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{object, rights};
use sap_rt::channels::Acceptor;
use sap_rt::runtime::{self, Resources};
use sap_rt::{account, startup, tcb, timer};

use crate::memory::Memory;
use crate::objects::{new_badged, new_object, new_slot, slot};
use crate::power::How;
use crate::serve::Service;
use crate::supervisor::{Objects, Supervisor};

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
/// Where its ends of channels are mapped, and how many objects each client may use on
/// one: a client's own few, as compositions are released once they are filled.
const CHANNELS: usize = 0x30_0000_0000;
const OBJECTS: usize = 16;
/// log2 of the untyped memory the supervisor's own objects are made from:
/// its timer with a notification, and reply objects.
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
        memory: runtime::Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let bootstrap = read_bootstrap(startup);
    let import = |index| startup::import(startup, index).expect("supervisor: no such import");

    let memory = new_slot().expect("supervisor: a slot");
    account::allocate(process_slot::ACCOUNT, OBJECTS_BITS, slot(memory))
        .expect("supervisor: memory for its objects");
    let mut supervisor = Supervisor::new(Objects::new(
        memory,
        import(bootstrap.get_endpoint()),
        import(bootstrap.get_loader()),
        startup.timer_hz,
    ));

    // Into slots like other instances'.
    let own = |index| {
        let at = new_slot().expect("supervisor: a slot");
        let moved = slot(at).move_from(slot(import(index)));
        moved.expect("supervisor: the loader's account");
        at
    };
    let loaders = Memory {
        account: own(bootstrap.get_loaders_account()),
        control: own(bootstrap.get_loaders_control()),
    };
    let adopted = supervisor.adopt_loader(loaders);
    adopted.expect("supervisor: the loader");

    supervisor.hold("asidPool", import(bootstrap.get_asid_pool()));
    supervisor.hold("memoryStatus", import(bootstrap.get_memory_status()));
    supervisor.hold("machine", import(bootstrap.get_machine()));
    let compositions = supervisor
        .compositions()
        .expect("supervisor: its compositions");
    supervisor.hold("compositions", compositions);
    for (name, how) in [("power", How::InOrder), ("powerAtOnce", How::AtOnce)] {
        let power = supervisor.power(how);
        supervisor.hold(name, power.expect("supervisor: its power"));
    }
    grant(&mut supervisor, bootstrap).expect("supervisor: its grants");

    let composition = bootstrap
        .get_composition()
        .expect("supervisor: its composition");
    supervisor
        .enact(composition)
        .expect("supervisor: enact its composition");
    serve(supervisor)
}

impl Objects {
    /// Make those it lacks from the untyped memory `memory`, so that this thread hears of
    /// the notification's signals while it receives on `endpoint`.
    fn new(memory: usize, endpoint: usize, loader: usize, timer_hz: u64) -> Self {
        let notification = new_object(memory, object::NOTIFICATION, 0);
        let notification = notification.expect("supervisor: its notification");
        let bound = tcb::bind_notification(process_slot::TCB, notification);
        bound.expect("supervisor: bind its notification");

        let timer = new_object(memory, object::TIMER, 0).expect("supervisor: its timer");
        let signal = new_badged(notification, rights::WRITE, signal::OWN);
        let signal = signal.expect("supervisor: its timer's signal");
        let set = timer::set_notification(timer, signal);
        set.expect("supervisor: its timer's notification");
        Objects {
            endpoint,
            notification,
            timer,
            memory,
            loader,
            timer_hz,
        }
    }
}

/// The supervisor's bootstrap message, read in place.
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

/// Receive and answer, forever: the instances report their exits and faults to
/// `supervisor`, and call the interfaces it serves, on channels too. Its timer says when
/// to start again those that failed.
fn serve(mut supervisor: Supervisor) -> ! {
    let listener = Listener {
        endpoint: supervisor.endpoint,
        reply: supervisor.fresh_reply(),
        space: process_slot::CNODE,
        outgoing: supervisor.outgoing,
        window: Window {
            space: process_slot::CNODE,
            first: supervisor.window,
            count: MAX_CAPABILITIES,
        },
    };

    let mut service = Service::new(supervisor);
    let mut channels = Acceptor::with(service.own_ends(), CHANNELS, OBJECTS, true);
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run_with(&mut channels, &mut answer, &mut service);
    panic!("supervisor: receive: {error:?}");
}
