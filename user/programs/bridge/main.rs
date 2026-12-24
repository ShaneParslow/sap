//! The bridge between sap and another machine at the end of a serial port, whose programs
//! call sap's objects as if they were their own (`bridge.capnp`).
//!
//! `sap_remote` is the protocol between the machines, standard Cap'n Proto RPC, and
//! `sap_line` tells the bytes of one connection from those of the next. This program
//! carries them to and from the port (`interfaces/system/serial.capnp`), and does the
//! calls (`calls`). To sap's servers it is a client like any other, which holds
//! the capabilities the other machine uses, for as long as that has a use for them.
//!
//! What the other machine says is acted on in order, one thing at a time.
//! TODO: more than one connection, once there is something with more than one line.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod calls;

/// Generated from the component schema of `bridge`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod bridge_capnp {
        include!(concat!(env!("OUT_DIR"), "/bridge/bridge_capnp.rs"));
    }
}

use alloc::rc::Rc;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::bridge_capnp::bridge_bootstrap;
use sap_interfaces::rpc::{devices, serial_port};
use sap_line::{Decoder, Frame, Session};
use sap_process::process_slot;
use sap_remote::{Capability, Connection, Event};
use sap_rpc::{CALL_WORDS, Error, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::OwnedSlot;
use sap_rt::{print, println, startup};

use calls::{Held, Machine};

/// The longest message the other machine may send, in words: more than any call within
/// sap takes, and little beside this program's memory.
const LONGEST: usize = 4096;

/// The most bytes sent by one call on the port: what a kernel message has room for,
/// besides the call's own words, and the params' two.
const MAX_WRITE: usize = (MAX_MESSAGE_LENGTH - CALL_WORDS - 2) * size_of::<u64>();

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
        .get_root::<bridge_bootstrap::Reader>()
        .expect("bridge: bootstrap message");
    let import = |index| startup::import(startup, index).expect("bridge: no such import");
    print::set_log(import(bootstrap.get_log()));

    let port = serial_port(import(bootstrap.get_devices())).expect("bridge: the serial port");
    let object = OwnedSlot::take(import(bootstrap.get_object())).expect("bridge: its object");
    println!("ready for the other end of the serial port");
    carry(&port, &Rc::new(object))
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

/// Serve whoever is at the other end of `port`, one after the other, giving each
/// `object`.
fn carry(port: &OwnedSlot, object: &Rc<OwnedSlot>) -> ! {
    let mut port = serial_port::Client(Object::new(port.number()));
    let mut decoder = Decoder::new();
    let machine = Machine::new();
    let mut current: Option<Client> = None;
    loop {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let read = port.read(&mut words, |_, _| ());
        let read = read.expect("bridge: read from the port");
        let read = read.get().expect("bridge: what was read");
        let frames = decoder.take(read.get_data().expect("bridge: what was read"));

        for frame in frames {
            // Who opens a connection has the line now, whatever became of the last one.
            // TODO: have the port tell when the line is closed: whoever goes without a
            // goodbye has their capabilities held here until the next one comes.
            if !current.as_ref().is_some_and(|client| client.has(&frame)) {
                match Client::accept(&frame, &machine, object) {
                    Some(client) => current = Some(client),
                    None => {
                        send(&mut port, &Session::refuse(&frame));
                        continue;
                    }
                }
            }
            let Some(client) = &mut current else {
                continue;
            };
            let (answer, is_over) = client.receive(frame);
            send(&mut port, &answer);
            if is_over {
                current = None;
            }
        }
    }
}

/// Send `bytes` to `port`. If its driver fails, the other end finds something missing.
fn send(port: &mut serial_port::Client<Object>, bytes: &[u8]) {
    for piece in bytes.chunks(MAX_WRITE) {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let sent = port.write(&mut words, |mut params, _| params.set_data(piece));
        if let Err(error) = sent {
            println!("write to the port: {error:?}");
            return;
        }
    }
}

/// Who is at the other end: a connection on the line, and in it one of RPC.
struct Client {
    session: Session,
    connection: Connection<Rc<Held>>,
    machine: Machine,
}

impl Client {
    /// The one whose connection `frame` opens, if it opens one, given `object`.
    fn accept(frame: &Frame, machine: &Machine, object: &Rc<OwnedSlot>) -> Option<Self> {
        let session = Session::accept(frame)?;
        let first = machine.first(object);
        Some(Client {
            session,
            connection: Connection::new(first, LONGEST),
            machine: machine.clone(),
        })
    }

    fn has(&self, frame: &Frame) -> bool {
        self.session.has(frame)
    }

    /// Act on `frame`, the next of this connection: what to send for it, and whether the
    /// connection is over.
    fn receive(&mut self, frame: Frame) -> (Vec<u8>, bool) {
        let bytes = match self.session.receive(frame) {
            Ok(bytes) => bytes,
            Err(sap_line::Error::Ended) => return (self.session.end(), true),
            Err(sap_line::Error::Lost) => {
                println!("something was lost on the line");
                return (self.session.end(), true);
            }
        };

        let received = self.connection.receive(&bytes);
        self.answer_calls();
        let mut answer = self.session.send(&self.connection.take_output());
        match &received {
            Ok(()) | Err(sap_remote::Error::Ended) => {}
            Err(error) => println!("the other end is cut off: {error:?}"),
        }
        if received.is_err() {
            answer.extend(self.session.end());
        }
        (answer, received.is_err())
    }

    /// Do the calls that came, one after the other.
    fn answer_calls(&mut self) {
        while let Some(event) = self.connection.next_event() {
            let Event::Called {
                id,
                object,
                method,
                params,
            } = event
            else {
                unreachable!("this end asks nothing");
            };
            for (_, capability) in &params.capabilities {
                if let Capability::Theirs(import) = capability {
                    self.connection.release(*import);
                }
            }
            let result = self.machine.call(&object, method, params);
            self.connection.answer(id, result);
        }
    }
}
