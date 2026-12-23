//! The store (`interfaces/system/store.capnp`): keeps values, in refs that belong
//! to storage accounts, for whoever has a capability to them.
//!
//! All of its objects are behind one endpoint. The clients of its two exports call
//! the top storage account of what is lasting and of what is temporary, and each
//! capability the store gives has a badge that says which object it is to
//! (`object`). `serve` answers the calls; `graph` has the objects, and counts what
//! each account uses; `value` is what a ref holds.
//!
//! All of it is in memory. With a disk, the store also saves what is lasting there
//! (`saved`), and starts from what is there; without, everything goes with the store.
//!
//! A store that ends takes along what isn't saved, so it mustn't run out of
//! memory. What accounts may use together is limited to less than it has, and
//! since memory can be free in pieces too small to use, whatever adds something
//! first checks that there is enough in one (`memory`).
//!
//! Clients that open a channel to it, with any of its capabilities, can write
//! and read longer values, and go on before the answers are there.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod disk;
mod graph;
mod memory;
mod object;
mod records;
mod saved;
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

use alloc::vec;
use core::mem::ManuallyDrop;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::store_capnp::store_bootstrap;
use sap_process::process_slot;
use sap_rpc::{Listener, MAX_CAPABILITIES, Window};
use sap_rt::abi::object::REPLY;
use sap_rt::channels::{Acceptor, MAX_ANSWER, Place, Room};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, untyped};

use crate::saved::Saved;
use crate::serve::{Limits, Service};

/// How many clients have a channel at once, and how many of the store's objects
/// each uses on it. The others call through the kernel.
const MAX_CHANNELS: usize = 8;
const MAX_OBJECTS: usize = 32;

/// The longest call on a channel, in words: a write of the longest value that an
/// answer can have, with what a call has more around it.
const CALL_WORDS: usize = MAX_ANSWER + 32;

/// Where the channels are mapped: addresses nothing else here uses.
const CHANNELS: usize = 0x3c_0000_0000;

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
    if let Some(log) = startup::import(startup, bootstrap.get_log()) {
        print::set_log(log);
    }
    let first = slots::alloc_range(Room::slots(MAX_CHANNELS)).expect("store: slots");
    let room = Room::new(first, CHANNELS, MAX_CHANNELS).expect("store: room for channels");
    let mut buffers = vec![[0; CALL_WORDS]; MAX_CHANNELS];
    let buffers = buffers.first_chunk_mut::<MAX_CHANNELS>().expect("as many");
    let mut objects = [[None; MAX_OBJECTS]; MAX_CHANNELS];
    let adopted = slots::alloc_range(Place::slots(MAX_CHANNELS, MAX_OBJECTS));
    let places = Place::each(buffers, &mut objects, adopted.expect("store: slots"));
    let mut acceptor = Acceptor::new(&room, places);
    let mut channels = [const { None }; MAX_CHANNELS];

    let mut answer = vec![0; MAX_ANSWER];

    // Last, when the store has all else that it needs: what it saved may take
    // the rest of its memory.
    let limits = Limits {
        lasting: bootstrap.get_limit(),
        temporary: bootstrap.get_temporary_limit(),
    };
    let devices = startup::import(startup, bootstrap.get_devices());
    let mut service = Service::new(limits);
    if let Some(devices) = devices {
        let may_make = bootstrap.get_make_volume();
        let timer = acceptor.timer().expect("store: a timer");
        // Its own as long as the store runs.
        let timer = ManuallyDrop::new(timer).number();
        let find = || Saved::open(devices, may_make, limits.lasting, timer, startup.timer_hz);
        if let Err(why) = service.open(find) {
            println!("store: {why:?}");
            sap_rt::exit(1)
        }
    }

    let error = listener.run_timed(&mut channels, &mut acceptor, &mut answer, &mut service);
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
