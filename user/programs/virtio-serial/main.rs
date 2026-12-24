//! The driver of a virtio serial port: serves it, whose registers, interrupt and memory
//! it gets as arguments, as a `SerialPort` (`interfaces/system/serial.capnp`). `port`
//! talks to the device; this file is the server around it.
//!
//! A read that finds nothing is answered later, when the device interrupts. A write is
//! done before anything else is. When the device breaks, so does this program: its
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

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::virtio_serial_capnp::virtio_serial_bootstrap;
use sap_interfaces::methods as ordinals;
use sap_interfaces::rpc::serial_port;
use sap_interfaces::serial_capnp::serial_port as methods;
use sap_process::process_slot;
use sap_rpc::{
    Answer, Answered, Exception, Gives, Listener, NoChannels, Postponed, RETURN_WORDS, Request,
    Serve, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, tcb, untyped};

use port::{Parts, Port};

/// The most bytes that one read returns: what an answer by the kernel has room for,
/// besides its own words, and the results' two.
const LONGEST: usize = (MAX_MESSAGE_LENGTH - RETURN_WORDS - 2) * size_of::<u64>();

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
        .get_root::<virtio_serial_bootstrap::Reader>()
        .expect("virtio-serial: bootstrap message");
    let import = |index| startup::import(startup, index).expect("virtio-serial: no such import");
    print::set_log(import(bootstrap.get_log()));

    let objects = Objects::new();
    let port = Port::start(Parts {
        registers: import(bootstrap.get_registers()),
        interrupt: import(bootstrap.get_interrupt()),
        notification: objects.notification,
        events: import(bootstrap.get_events()),
        requests: import(bootstrap.get_requests()),
        input: import(bootstrap.get_input()),
        output: import(bootstrap.get_output()),
    });
    let port = port.expect("virtio-serial: start the device");
    println!("a serial port");

    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: objects.replies[0],
        space: process_slot::CNODE,
        // It has no objects to give, and no call on it brings capabilities.
        outgoing: 0,
        window: Window::NONE,
    };
    let mut service = Service {
        port,
        reader: None,
        reply: objects.replies[1],
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run_with(&mut NoChannels, &mut answer, &mut service);
    panic!("virtio-serial: receive: {error:?}");
}

/// What the driver has of the kernel's, from a page of its account.
struct Objects {
    /// Bound to the program's thread, for the device's interrupts.
    notification: usize,
    /// One for the call that waits, and one for the others.
    replies: [usize; 2],
}

impl Objects {
    fn new() -> Self {
        let page = slots::alloc().expect("virtio-serial: a slot");
        account::allocate(process_slot::ACCOUNT, 12, slot(page))
            .expect("virtio-serial: a page of its account");
        let new = |kind| {
            let made = slots::alloc().expect("virtio-serial: a slot");
            untyped::retype(page, kind, 0, slot(made), 1).expect("virtio-serial: an object");
            made
        };

        let notification = new(object::NOTIFICATION);
        tcb::bind_notification(process_slot::TCB, notification)
            .expect("virtio-serial: bind its notification");
        Objects {
            notification,
            replies: [new(object::REPLY), new(object::REPLY)],
        }
    }
}

/// The port, as every client has it.
struct Service {
    port: Port,
    /// The read that waits for something to arrive.
    reader: Option<Postponed>,
    /// The reply object that isn't in use, if there is no such read.
    reply: usize,
}

impl Service {
    /// Answer the read that waits, if there is something for it now.
    fn answer_reader(&mut self) {
        if self.port.available() == 0 {
            return;
        }
        let Some(reader) = self.reader.take() else {
            return;
        };
        let mut words = [0; MAX_MESSAGE_LENGTH];
        self.reply = reader.results::<methods::read_results::Owned>(&mut words, |results| {
            read_into(&mut self.port, results);
            Ok(())
        });
    }
}

/// Put the next bytes of `port` into `results`.
fn read_into(port: &mut Port, results: methods::read_results::Builder) {
    let length = port.available().min(LONGEST);
    port.read(results.init_data(length as u32));
}

impl Serve for Service {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let method = request.method;
        let is_read = method.interface == serial_port::INTERFACE
            && usize::from(method.ordinal) == ordinals::serial_port::READ;
        if is_read && self.reader.is_some() {
            return answer.exception(&Exception::failed("another call waits for it already"));
        }

        if is_read && self.port.available() == 0 {
            return match request.postpone() {
                Some(reader) => {
                    self.reader = Some(reader);
                    answer.postponed()
                }
                None => answer.exception(&Exception::failed("a read that nobody waits for")),
            };
        }
        let answered = serial_port::serve(self, request, answer);
        // A write may have waited while something arrived.
        self.answer_reader();
        answered
    }

    fn signalled(&mut self) {
        self.port.look();
        self.answer_reader();
    }

    fn next_reply(&mut self) -> usize {
        self.reply
    }
}

impl serial_port::Server for Service {
    /// There is something to read.
    fn read(
        &mut self,
        _: &Request,
        _: methods::read_params::Reader,
        results: methods::read_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        read_into(&mut self.port, results);
        Ok(())
    }

    fn write(
        &mut self,
        _: &Request,
        params: methods::write_params::Reader,
        _: methods::write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        for bytes in params.get_data()?.chunks(port::MAX_WRITE) {
            self.port.write(bytes);
        }
        Ok(())
    }
}
