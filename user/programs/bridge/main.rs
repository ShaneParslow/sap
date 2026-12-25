//! The bridge between sap and another machine at the end of a serial port, whose programs
//! call sap's objects as if they were their own, and sap's programs theirs
//! (`bridge.capnp`).
//!
//! `sap_remote` is the protocol between the machines, standard Cap'n Proto RPC, and
//! `sap_line` tells the bytes of one connection from those of the next. This program
//! carries them to and from the port (`interfaces/system/serial.capnp`), and makes the
//! calls. To sap's servers it is a client like any other, which holds the capabilities
//! the other machine uses (`held`), for as long as that has a use for them. To sap's
//! programs it is the server of the other machine's objects (`stubs`).
//!
//! The main thread has all that is remembered, and never waits for a server (`bridge`).
//! The others wait for it: one for what comes from the port, one with a channel
//! (`on_channel`), and one for each call through the kernel at the same time
//! (`by_kernel`), or on a channel if it is too long for the kernel (`long_calls`). `work` is
//! what they say to each other.
//!
//! TODO: more than one connection, once there is something with more than one line.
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
mod long_calls;
mod on_channel;
mod stubs;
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
use sap_interfaces::rpc::{devices, serial_port};
use sap_process::process_slot;
use sap_rpc::{Error, Listener, NoChannels, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::queue::{Queue, server_signal};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::OwnedSlot;
use sap_rt::threads::Threads;
use sap_rt::timers::Timer;
use sap_rt::{notification, print, println, startup, tcb};

use bridge::{Bridge, Shared, Start};
use long_calls::LongCalls;
use work::{Event, Jobs};

/// Where the heap grows, and where the stacks of the threads are.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
const STACKS: usize = 0x3c_0000_0000;
/// How large each of those is.
const STACK_PAGES: usize = 6;
/// The priority that all threads have, the component's own (`bridge.capnp`).
const PRIORITY: usize = 255;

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
        .get_root::<bridge_bootstrap::Reader>()
        .expect("bridge: bootstrap message");
    let import = |index| startup::import(startup, index).expect("bridge: no such import");
    print::set_log(import(bootstrap.get_log()));

    let endpoint = import(bootstrap.get_endpoint());
    let port = serial_port(import(bootstrap.get_devices())).expect("bridge: the serial port");
    let object = OwnedSlot::take(import(bootstrap.get_object())).expect("bridge: its object");

    // What the threads wait for, and the locks of what they share.
    let mut notifications = Pool::new(object::NOTIFICATION);
    let mut notification = || notifications.take().expect("bridge: a notification");
    let own = notification();
    tcb::bind_notification(process_slot::TCB, own).expect("bridge: bind its notification");
    let (for_channel, for_kernel) = (notification(), notification());
    let own_signal = server_signal(own).expect("bridge: a signal of its own");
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

    let mut threads = Threads::new(STACKS, STACK_PAGES, PRIORITY);
    let (to_read, to_call) = (shared.clone(), shared.clone());
    let from = port.number();
    let reading = threads.start(Box::new(move || read(from, &to_read)));
    reading.expect("bridge: a thread that reads");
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

    let timer = Timer::new(own, sap_channel::signal::OWN).expect("bridge: a timer");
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
        port: port.number(),
        endpoint,
        shared,
        threads,
        replies,
        timer: timer.number(),
        second: startup.timer_hz,
    });
    println!("ready for the other end of the serial port");

    // TODO: channels for its clients, for calls longer than the kernel's messages: they
    // need answers that are postponed on a channel.
    let mut answer = vec![0; MAX_MESSAGE_LENGTH];
    let error = listener.run_with(&mut NoChannels, &mut answer, &mut bridge);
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

/// The first serial port of the device manager at `devices`.
fn serial_port(devices: usize) -> Result<OwnedSlot, Error> {
    let arrives = OwnedSlot::empty().expect("bridge: a slot");
    let mut devices = devices::Client(Object {
        capability: devices,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let reply = devices.serial_port(&mut words, |_, _| ())?;
    let port = reply.get()?.port_slot(&reply.capabilities());
    port.and_then(OwnedSlot::take).ok_or(Error::Malformed)
}
