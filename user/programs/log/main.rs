//! The log service: writes what components send to the log
//! (`interfaces/system/log.capnp`) to the kernel's debug console, each line after
//! the name of the component that wrote it. A call's badge says which
//! client it is; the supervisor, which made each client's capability for
//! its route, says which component a badge is (`parent::CLIENT`). The
//! service asks once per client and remembers.
//!
//! Clients that open a channel to it (`sap_rt::channels`) can send longer
//! texts, and go on before they are written.
//!
//! It runs without a heap.
//! TODO: own the console (the UART, from the device supervisor) instead of
//! the debug syscall; levels, a ring of recent lines, readers (I6).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schemas of `log`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod log_capnp {
        include!(concat!(env!("OUT_DIR"), "/log/log_capnp.rs"));
    }
}

use core::fmt::Write;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::log_capnp::log_bootstrap;
use sap_interfaces::log_capnp::log::{write_params, write_results};
use sap_interfaces::rpc::log;
use sap_process::{Startup, parent, process_slot};
use sap_rpc::{Exception, Gives, Listener, MAX_CAPABILITIES, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, Place, Room};
use sap_rt::print::Console;
use sap_rt::slots::slot;
use sap_rt::{account, endpoint, startup, untyped};

/// How many clients the service remembers the names of. One more takes the
/// place of the one that came first.
const MAX_CLIENTS: usize = 16;

/// How many clients have a channel at once, and the longest call they make
/// through one, in words.
const MAX_CHANNELS: usize = 4;
const CALL_WORDS: usize = 512;
/// How many capabilities to the log a client uses on its channel: it is one log,
/// whichever it writes through.
const MAX_OBJECTS: usize = 4;

/// Where the channels are mapped: addresses nothing else here uses.
const CHANNELS: usize = 0x3c_0000_0000;

struct Client {
    badge: usize,
    name: [u8; parent::MAX_NAME],
    len: usize,
    /// Whether its next character starts a line.
    at_line_start: bool,
}

impl Client {
    /// Ask the supervisor which component `badge` is; `None` if it says
    /// none.
    fn ask(badge: usize) -> Option<Self> {
        let mut out = [0usize; 1 + parent::MAX_NAME / 8];
        let reply = endpoint::call(
            process_slot::PARENT,
            parent::CLIENT,
            &[badge],
            &[],
            &mut out,
        )
        .ok()?;
        if reply.info.label() != 0 {
            return None;
        }
        let len = out[0]
            .min(parent::MAX_NAME)
            .min((reply.info.length().saturating_sub(1)) * 8);
        let mut name = [0; parent::MAX_NAME];
        for (i, byte) in name.iter_mut().enumerate().take(len) {
            *byte = (out[1 + i / 8] >> (8 * (i % 8))) as u8;
        }
        Some(Self {
            badge,
            name,
            len,
            at_line_start: true,
        })
    }

    fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.len]).unwrap_or("?")
    }

    /// Write `text` to the console, each line after this client's name.
    fn write(&mut self, text: &str) {
        for line in text.split_inclusive('\n') {
            if self.at_line_start {
                let _ = write!(Console, "{}: ", self.name());
            }
            let _ = Console.write_str(line);
            self.at_line_start = line.ends_with('\n');
        }
    }
}

/// The receive side of the log's endpoint, from the bootstrap message.
fn endpoint(startup: &'static Startup) -> Result<usize, capnp::Error> {
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let imports = reader.get_root::<log_bootstrap::Reader>()?;
    Ok(startup::import(startup, imports.get_endpoint()).expect("log: no such import"))
}

#[unsafe(no_mangle)]
fn sap_main(a0: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(a0) };
    let endpoint = endpoint(startup).expect("log: bootstrap message");
    // A reply object, from a page of the service's account.
    let (page, reply) = (startup.free.start, startup.free.start + 1);
    account::allocate(process_slot::ACCOUNT, 12, slot(page)).expect("log: a page of its account");
    untyped::retype(page, object::REPLY, 0, slot(reply), 1).expect("log: reply object");

    // The slots after it: for the capabilities that a call brings, those that
    // stay as objects of a channel's, and the channels' own.
    let window = reply + 1;
    let adopted = window + MAX_CAPABILITIES;
    let channels = adopted + Place::slots(MAX_CHANNELS, MAX_OBJECTS);
    assert!(
        channels + Room::slots(MAX_CHANNELS) <= startup.free.end,
        "log: slots"
    );

    let listener = Listener {
        endpoint,
        reply,
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        window: Window {
            space: process_slot::CNODE,
            first: window,
            count: MAX_CAPABILITIES,
        },
    };
    let room = Room::new(channels, CHANNELS, MAX_CHANNELS).expect("log: room for channels");
    let mut objects = [[None; MAX_OBJECTS]; MAX_CHANNELS];
    let mut buffers = [[0; CALL_WORDS]; MAX_CHANNELS];
    let places = Place::each(&mut buffers, &mut objects, adopted);
    let mut acceptor = Acceptor::new(&room, places);
    let mut channels = [const { None }; MAX_CHANNELS];

    let mut service = Service {
        clients: [const { None }; MAX_CLIENTS],
        next: 0,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(
        &mut channels,
        &mut acceptor,
        &mut answer,
        |request, answer| log::serve(&mut service, request, answer),
    );
    panic!("log: receive: {error:?}");
}

/// The log, as every client has it.
struct Service {
    clients: [Option<Client>; MAX_CLIENTS],
    /// The place of the next one, in turn.
    next: usize,
}

impl log::Server for Service {
    fn write(
        &mut self,
        request: &Request,
        params: write_params::Reader,
        _: write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let text = params.get_text()?.to_str()?;
        let badge = request.badge;
        if let Some(client) = self.clients.iter_mut().flatten().find(|c| c.badge == badge) {
            client.write(text);
            return Ok(());
        }

        let mut client = Client::ask(badge).ok_or_else(|| Exception::failed("not a client"))?;
        client.write(text);
        self.clients[self.next] = Some(client);
        self.next = (self.next + 1) % MAX_CLIENTS;
        Ok(())
    }
}
