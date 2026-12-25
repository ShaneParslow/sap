//! The driver of a virtio serial port: serves it, whose registers, interrupt and memory
//! it gets as arguments, as a `SerialPort` (`interfaces/system/serial.capnp`). `port`
//! talks to the device; this file is the server around it.
//!
//! Nothing here waits for the device: a read is answered once there are bytes, and a write
//! once the device has taken them all. When the device breaks, so does this program: its
//! supervisor starts it again, which resets the device.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod port;

/// Generated from the component schema of `virtio-serial`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod virtio_serial_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-serial/virtio_serial_capnp.rs"
        ));
    }
}

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::virtio_serial_capnp::virtio_serial_bootstrap;
use sap_interfaces::methods::serial_port as ordinals;
use sap_interfaces::rpc::serial_port;
use sap_interfaces::serial_capnp::serial_port as methods;
use sap_process::process_slot;
use sap_rpc::{
    Answer, Answered, Answers, Exception, Listener, MAX_CAPABILITIES, Request, Serve, Waiting,
    Window,
};
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, MAX_ANSWER};
use sap_rt::objects::Pool;
use sap_rt::queue::server_signal;
use sap_rt::runtime::{self, Resources};
use sap_rt::{print, println, slots, startup};

use port::{Parts, Port};

/// How many objects a client may use on its channel: the port, and it may bring that more
/// than once.
const OBJECTS: usize = 2;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<virtio_serial_bootstrap::Reader>()
        .expect("virtio-serial: bootstrap message");
    let import = |index| startup::import(startup, index).expect("virtio-serial: no such import");
    print::set_log(import(bootstrap.get_log()));

    // The device's interrupts signal the notification that clients' channels do.
    let mut channels = Acceptor::new(OBJECTS);
    let own = channels.notification();
    let own = own.expect("virtio-serial: its notification");
    let signal = server_signal(own.number()).expect("virtio-serial: a signal for interrupts");

    let port = Port::start(Parts {
        registers: import(bootstrap.get_registers()),
        registers_offset: bootstrap.get_registers_offset() as usize,
        interrupt: import(bootstrap.get_interrupt()),
        signal,
        events: import(bootstrap.get_events()),
        requests: import(bootstrap.get_requests()),
        input: import(bootstrap.get_input()),
        output: import(bootstrap.get_output()),
    });
    let port = port.expect("virtio-serial: start the device");
    println!("a serial port");

    let mut service = Service {
        port,
        reader: None,
        writer: None,
        replies: Pool::new(object::REPLY),
    };
    let window = slots::alloc_range(MAX_CAPABILITIES).expect("virtio-serial: slots");
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: service.next_reply(),
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        window: Window {
            space: process_slot::CNODE,
            first: window,
            count: MAX_CAPABILITIES,
        },
    };
    let mut answer = vec![0; MAX_ANSWER];
    let error = listener.run_with(&mut channels, &mut answer, &mut service);
    panic!("virtio-serial: receive: {error:?}");
}

/// The port, as every client has it.
struct Service {
    port: Port,
    /// The read that waits for something to arrive, and the write under way.
    reader: Option<Waiting>,
    writer: Option<Writer>,
    replies: Pool,
}

/// A write under way.
struct Writer {
    waiting: Waiting,
    bytes: Vec<u8>,
    /// How many of them the device was given.
    given: usize,
}

impl Service {
    /// Have `request` answered once it is done, if nothing else of its kind is under way.
    fn begin(&mut self, request: &Request<'_>) -> Result<(), Exception> {
        let busy = || Exception::failed("another call waits for that already");
        if request.method.interface != serial_port::INTERFACE {
            return Err(Exception::unimplemented());
        }
        match usize::from(request.method.ordinal) {
            ordinals::READ if self.reader.is_some() => Err(busy()),
            ordinals::READ => {
                self.reader = Some(request.wait());
                Ok(())
            }
            ordinals::WRITE if self.writer.is_some() => Err(busy()),
            ordinals::WRITE => {
                let params = request.params::<methods::write_params::Owned>()?;
                self.writer = Some(Writer {
                    waiting: request.wait(),
                    bytes: params.get_data()?.into(),
                    given: 0,
                });
                self.write_on();
                Ok(())
            }
            _ => Err(Exception::unimplemented()),
        }
    }

    /// Give the device what comes next of the write under way, if it takes more.
    fn write_on(&mut self) {
        if let Some(writer) = &mut self.writer {
            writer.given += self.port.write(&writer.bytes[writer.given..]);
        }
    }

    fn is_read(&self) -> bool {
        self.reader.is_some() && self.port.available() > 0
    }

    fn is_written(&self) -> bool {
        let is_given = |writer: &Writer| writer.given == writer.bytes.len();
        self.writer.as_ref().is_some_and(is_given) && self.port.is_written()
    }

    /// Answer the call `waiting` with what `write` makes of it. It comes back if there is no
    /// room for the answer now.
    fn give(
        replies: &mut Pool,
        answers: &mut Answers<'_, '_, '_>,
        waiting: Waiting,
        write: impl FnOnce(Answer<'_>) -> Answered,
    ) -> Option<Waiting> {
        match answers.give(waiting, write) {
            Ok(reply) => {
                if let Some(reply) = reply {
                    replies.give_back(reply);
                }
                None
            }
            Err(waiting) => Some(waiting),
        }
    }
}

impl Serve for Service {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        match self.begin(request) {
            // At once, if it is done already (`has_answers`).
            Ok(()) => answer.postponed(),
            Err(exception) => answer.exception(&exception),
        }
    }

    fn signalled(&mut self) {
        self.port.look();
        self.write_on();
    }

    fn has_answers(&self) -> bool {
        self.is_read() || self.is_written()
    }

    fn answer_waiting(&mut self, answers: &mut Answers<'_, '_, '_>) {
        if self.is_read()
            && let Some(reader) = self.reader.take()
        {
            let port = &mut self.port;
            let read = |answer: Answer<'_>| give_bytes(port, answer);
            self.reader = Self::give(&mut self.replies, answers, reader, read);
        }

        if self.is_written()
            && let Some(writer) = self.writer.take()
        {
            let written =
                |answer: Answer<'_>| answer.results::<methods::write_results::Owned>(|_, _| Ok(()));
            let waits = Self::give(&mut self.replies, answers, writer.waiting, written);
            self.writer = waits.map(|waiting| Writer { waiting, ..writer });
        }
    }

    fn client_ended(&mut self, badge: u64) {
        let is_theirs = |waiting: &Waiting| waiting.client() == Some(badge);
        self.reader.take_if(|reader| is_theirs(reader));
        self.writer.take_if(|writer| is_theirs(&writer.waiting));
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("virtio-serial: a reply object")
    }
}

/// Answer a read with the next bytes of `port`, as many as there are and fit.
fn give_bytes(port: &mut Port, answer: Answer<'_>) -> Answered {
    /// The words of the results besides the bytes.
    const RESULTS: usize = 1;

    let most = (answer.room() - RESULTS) * size_of::<u64>();
    let length = port.available().min(most);
    answer.results::<methods::read_results::Owned>(|results, _| {
        port.read(results.init_data(length as u32));
        Ok(())
    })
}
