//! The store (`interfaces/system/store.capnp`): keeps values in memory, in refs
//! that belong to storage accounts, for whoever has a capability to them.
//!
//! All of its objects are behind one endpoint, its export: the supervisor's
//! clients of that call the top storage account, and each capability the store
//! gives has a badge that says which object it is to (`object`). `serve`
//! answers the calls; `graph` has the objects, and counts what each account
//! uses; `value` is what a ref holds.
//!
//! A store that ends takes everything in it along, so it mustn't run out of
//! memory. What accounts may use together is limited to less than it has, and
//! since memory can be free in pieces too small to use, whatever adds something
//! first checks that there is enough in one (`memory`).
//! TODO: channels, for longer values; the capability a program is passed can't
//! open one yet.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod graph;
mod memory;
mod object;
mod serve;
mod value;

/// Generated from the component schema of `store`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod store_capnp {
        include!(concat!(env!("OUT_DIR"), "/store/store_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::store_capnp::store_bootstrap;
use sap_process::process_slot;
use sap_rpc::{Listener, MAX_CAPABILITIES, NoChannels, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object::REPLY;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, startup, untyped};

use crate::serve::Service;

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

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

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<store_bootstrap::Reader>()
        .expect("store: bootstrap message");
    let endpoint =
        startup::import(startup, bootstrap.get_endpoint()).expect("store: no endpoint import");

    let listener = Listener {
        endpoint,
        reply: new_reply(),
        space: process_slot::CNODE,
        outgoing: slots::alloc_range(MAX_CAPABILITIES).expect("store: slots"),
        window: Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_CAPABILITIES).expect("store: slots"),
            count: MAX_CAPABILITIES,
        },
    };
    let mut service = Service::new(bootstrap.get_limit());
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut [], &mut NoChannels, &mut answer, |request, answer| {
        serve::serve(&mut service, request, answer)
    });
    panic!("store: receive: {error:?}");
}

/// A new reply object, from a page of the store's account.
fn new_reply() -> usize {
    let page = slots::alloc().expect("store: a slot");
    account::allocate(process_slot::ACCOUNT, 12, slot(page)).expect("store: a page of its account");

    let reply = slots::alloc().expect("store: a slot");
    untyped::retype(page, REPLY, 0, slot(reply), 1).expect("store: reply object");
    reply
}
