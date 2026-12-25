//! The bridge between sap and other machines, at the end of a serial port or connected by
//! TCP, whose programs call sap's objects as if they were their own, and sap's programs
//! theirs (`bridge.capnp`).
//!
//! `sap_remote` is the protocol between the machines, standard Cap'n Proto RPC. Under it,
//! `sap_secure` encrypts each connection, and says who is at the other end (`identity`).
//! `transports` has the connections: on the serial port (`interfaces/system/serial.capnp`),
//! where `sap_line` tells the bytes of one from those of the next, and by TCP (`sockets`).
//! To sap's servers this program is a client like any other, which holds the capabilities
//! the other machines use (`held`), for as long as they have a use for them. To sap's
//! programs it is the server of the other machines' objects (`stubs`).
//!
//! The main thread has all that is remembered, and never waits for a server (`bridge`),
//! except for the store with a new owner, and for the serial port to take what is sent.
//! The others wait for it: one for what comes from the port, one with a channel
//! (`on_channel`), and one for each call through the kernel at the same time
//! (`by_kernel`), or on a channel if it is too long for the kernel (`long_calls`). `work` is
//! what they say to each other.
//!
//! TODO: cut off another machine that has this program remember too much. It may ask
//! faster than sap's servers answer, and only the memory of this program ends that.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod bridge;
mod by_kernel;
mod held;
mod identity;
mod long_calls;
mod on_channel;
mod sockets;
mod stubs;
mod transports;
mod work;

/// Generated from the component schema of `bridge`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod bridge_capnp {
        include!(concat!(env!("OUT_DIR"), "/bridge/bridge_capnp.rs"));
    }
}

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::bridge_capnp::bridge_bootstrap;
use sap_interfaces::component_capnp::NO_IMPORT;
use sap_interfaces::rpc::{devices, serial_port};
use sap_process::process_slot;
use sap_rpc::{Error, Give, Listener, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, MAX_ANSWER, Room};
use sap_rt::objects::Pool;
use sap_rt::queue::{Queue, server_signal};
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, OwnedSlot};
use sap_rt::threads::Threads;
use sap_rt::{notification, print, println, startup};

use bridge::{Bridge, Shared, Start};
use identity::Identity;
use long_calls::LongCalls;
use sockets::Sockets;
use transports::Transports;
use work::{Event, Jobs};

/// How large the stacks of the threads are.
const STACK_PAGES: usize = 6;
/// The priority that all threads have, the component's own (`bridge.capnp`).
const PRIORITY: usize = 255;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<bridge_bootstrap::Reader>()
        .expect("bridge: bootstrap message");
    let import = |index| startup::import(startup, index).expect("bridge: no such import");
    print::set_log(import(bootstrap.get_log()));

    let endpoint = import(bootstrap.get_endpoint());
    let port = serial_port(import(bootstrap.get_devices())).expect("bridge: the serial port");
    let network = bootstrap.get_network();
    let network = (network != NO_IMPORT).then(|| import(network));
    let object = OwnedSlot::take(import(bootstrap.get_object())).expect("bridge: its object");

    let state = bootstrap.get_state();
    let state = (state != NO_IMPORT).then(|| import(state));
    let access = bootstrap
        .get_access()
        .which()
        .expect("bridge: who may connect");
    let identity = Identity::open(import(bootstrap.get_random()), state, access);
    let identity = identity.expect("bridge: the machine's key");
    let key = identity.public();

    // What the threads wait for, and the locks of what they share.
    let mut notifications = Pool::new(object::NOTIFICATION);
    let mut notification = || notifications.take().expect("bridge: a notification");
    // The main thread's is the one that the network's answers signal.
    let mut channels = Acceptor::new(0);
    let own = channels.notification();
    let own = own.expect("bridge: its notification");
    let (for_channel, for_kernel) = (notification(), notification());
    let own_signal = server_signal(own.number()).expect("bridge: a signal of its own");
    let shared = Arc::new(Shared {
        events: Arc::new(Queue::new(own_signal, notification())),
        on_channel: Jobs {
            queue: Queue::new(for_channel, notification()),
            notification: for_channel,
        },
        by_kernel: Jobs {
            queue: Queue::new(for_kernel, notification()),
            notification: for_kernel,
        },
        long_calls: Arc::new(LongCalls::new(notification())),
        was_received: notification(),
    });

    let mut threads = Threads::new(STACK_PAGES, PRIORITY);
    if let Some(port) = &port {
        let (from, to_read) = (port.number(), shared.clone());
        let reading = threads.start(Box::new(move || read(from, &to_read)));
        reading.expect("bridge: a thread that reads");
    }
    let to_call = shared.clone();
    let calling = threads.start(Box::new(move || {
        let shared = &*to_call;
        on_channel::work(
            &shared.on_channel,
            &shared.long_calls,
            &shared.events,
            endpoint,
        )
    }));
    calling.expect("bridge: a thread with a channel");
    let to_call = shared.clone();
    let calling = threads.start(Box::new(move || {
        let shared = &*to_call;
        by_kernel::work(
            &shared.by_kernel,
            &shared.long_calls,
            &shared.events,
            endpoint,
        )
    }));
    calling.expect("bridge: a thread that calls");

    let place = slots::alloc_range(Room::slots(1)).expect("bridge: slots");
    let room = Room::new(place, 1).expect("bridge: room for a channel");
    let mut buffer = vec![0; MAX_ANSWER];
    let sockets = network.map(|network| {
        let asker = room.open_asker(0, network, Window::NONE, &mut buffer);
        let mut asker = asker.expect("bridge: a channel to the network");
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let object = asker.adopt(Give::copy(network), &mut words);
        let object = object.expect("bridge: the network");
        Sockets::new(asker, object, bootstrap.get_port())
    });
    let second = startup.timer_hz;
    let port = port.as_ref().map(OwnedSlot::number);
    let mut transports = Transports::new(identity, port, sockets, second);
    transports.go_on();

    let timer = channels.timer().expect("bridge: a timer");
    let mut replies = Pool::new(object::REPLY);
    let listener = Listener {
        endpoint,
        reply: replies.take().expect("bridge: a reply object"),
        space: process_slot::CNODE,
        outgoing: 0,
        window: by_kernel::window(),
    };
    let mut bridge = Bridge::new(Start {
        object,
        transports,
        endpoint,
        shared,
        threads,
        replies,
        timer: timer.number(),
        second,
    });
    println!("ready for other machines, with the key {key}");

    // TODO: channels for its clients, for calls longer than the kernel's messages: they
    // need answers that are postponed on a channel.
    let mut answer = vec![0; MAX_MESSAGE_LENGTH];
    let error = listener.run_with(&mut channels, &mut answer, &mut bridge);
    panic!("receiving failed: {error:?}");
}

/// Read from the serial port `port`, a piece at a time.
fn read(port: usize, shared: &Shared) -> ! {
    let mut port = serial_port::Client(Object::new(port));
    let mut words = vec![0; MAX_MESSAGE_LENGTH];
    loop {
        let read = port.read(&mut words, |_, _| ());
        let read = read.expect("bridge: read from the port");
        let read = read.get().expect("bridge: what was read");
        let bytes = read.get_data().expect("bridge: what was read");
        shared.events.add(Event::Received(bytes.into()));
        notification::wait(shared.was_received).expect("bridge: wait");
    }
}

/// The first serial port of the device manager at `devices`, if there is any.
fn serial_port(devices: usize) -> Result<Option<OwnedSlot>, Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let count = devices::Client(Object::new(devices)).serial_ports(&mut words, |_, _| ())?;
    if count.get()?.get_count() == 0 {
        return Ok(None);
    }

    let arrives = OwnedSlot::empty().expect("bridge: a slot");
    let mut devices = devices::Client(Object {
        capability: devices,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let reply = devices.serial_port(&mut words, |_, _| ())?;
    let port = reply.get()?.port_slot(&reply.capabilities());
    let port = port.and_then(OwnedSlot::take).ok_or(Error::Malformed)?;
    Ok(Some(port))
}
