//! The driver of a virtio network device: serves it, whose registers, interrupt and memory
//! it gets as arguments, as an `EthernetDevice` (`interfaces/system/ethernet.capnp`). `card`
//! talks to the device; this file is the server around it.
//!
//! A `receive` that finds nothing is answered later, when the device interrupts. Nothing
//! here waits for the device. When that breaks, so does this program: its supervisor
//! starts it again, which resets the device.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod card;

/// Generated from the component schema of `virtio-ethernet`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod virtio_ethernet_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-ethernet/virtio_ethernet_capnp.rs"
        ));
    }
}

use alloc::vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::virtio_ethernet_capnp::virtio_ethernet_bootstrap;
use sap_channel::signal;
use sap_interfaces::ethernet_capnp::ethernet_device as methods;
use sap_interfaces::methods as ordinals;
use sap_interfaces::rpc::ethernet_device;
use sap_process::process_slot;
use sap_rpc::{
    Answer, Answered, Answers, Exception, Gives, Listener, MAX_CAPABILITIES, Request, Serve,
    Waiting, Window,
};
use sap_rt::abi::{object, rights};
use sap_rt::channels::{Acceptor, MAX_ANSWER};
use sap_rt::objects::Pool;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{print, println, startup};

use card::{Card, LONGEST, Parts};

/// How many objects a client may use on its channel: the device, and it may bring that more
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
        .get_root::<virtio_ethernet_bootstrap::Reader>()
        .expect("virtio-ethernet: bootstrap message");
    let import = |index| startup::import(startup, index).expect("virtio-ethernet: no such import");
    print::set_log(import(bootstrap.get_log()));

    // The device's interrupts signal the notification that clients' channels do.
    let mut channels = Acceptor::new(OBJECTS);
    let own = channels.notification();
    let own = own.expect("virtio-ethernet: its notification");
    let interrupted = slots::alloc().expect("virtio-ethernet: a slot");
    slot(interrupted)
        .mint_from(slot(own.number()), rights::WRITE, signal::OWN)
        .expect("virtio-ethernet: a signal for interrupts");

    let card = Card::start(Parts {
        registers: import(bootstrap.get_registers()),
        registers_offset: bootstrap.get_registers_offset() as usize,
        interrupt: import(bootstrap.get_interrupt()),
        signal: interrupted,
        queues: import(bootstrap.get_queues()),
        received: [
            import(bootstrap.get_received0()),
            import(bootstrap.get_received1()),
            import(bootstrap.get_received2()),
            import(bootstrap.get_received3()),
        ],
        sent: [import(bootstrap.get_sent0()), import(bootstrap.get_sent1())],
    });
    let card = card.expect("virtio-ethernet: start the device");
    let [a, b, c, d, e, f] = card.address;
    println!("an Ethernet device with address {a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}");

    let mut service = Service {
        card,
        receiver: None,
        replies: Pool::new(object::REPLY),
    };
    let window = slots::alloc_range(MAX_CAPABILITIES).expect("virtio-ethernet: slots");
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
    panic!("virtio-ethernet: receive: {error:?}");
}

/// The device, as every client has it.
struct Service {
    card: Card,
    /// The call that waits for a frame to arrive.
    receiver: Option<Waiting>,
    replies: Pool,
}

impl Serve for Service {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let method = request.method;
        let is_receive = method.interface == ethernet_device::INTERFACE
            && usize::from(method.ordinal) == ordinals::ethernet_device::RECEIVE;
        if !is_receive {
            return ethernet_device::serve(self, request, answer);
        }

        if self.receiver.is_some() {
            return answer.exception(&Exception::failed("another call waits for frames already"));
        }
        if request.client().is_none() {
            let reason = "frames arrive on a channel only";
            return answer.exception(&Exception::failed(reason));
        }
        // Answered at once, if there is a frame (`has_answers`).
        self.receiver = Some(request.wait());
        answer.postponed()
    }

    fn signalled(&mut self) {
        self.card.look();
    }

    fn has_answers(&self) -> bool {
        self.receiver.is_some() && self.card.arrived().len() > 0
    }

    fn answer_waiting(&mut self, answers: &mut Answers<'_, '_, '_>) {
        let Some(receiver) = self.receiver.take() else {
            return;
        };
        let card = &mut self.card;
        match answers.give(receiver, |answer| give_frames(card, answer)) {
            Ok(Some(reply)) => self.replies.give_back(reply),
            Ok(None) => {}
            Err(receiver) => self.receiver = Some(receiver),
        }
    }

    fn client_ended(&mut self, badge: u64) {
        self.receiver
            .take_if(|receiver| receiver.client() == Some(badge));
    }

    fn next_reply(&mut self) -> usize {
        self.replies
            .take()
            .expect("virtio-ethernet: a reply object")
    }
}

/// Answer a `receive` with the frames that have arrived at `card`, as many as fit.
fn give_frames(card: &mut Card, answer: Answer<'_>) -> Answered {
    /// The words of the results besides the frames: their own, and the list's.
    const RESULTS: usize = 2;

    let mut room = answer.room() - RESULTS;
    let fitting = card.arrived().take_while(|length| {
        // A frame, and where it is.
        let words = length.div_ceil(size_of::<u64>()) + 1;
        let fits = words <= room;
        room -= if fits { words } else { 0 };
        fits
    });
    let count = fitting.count();
    if count == 0 {
        return answer.exception(&Exception::failed("no room for a frame"));
    }

    let answered = answer.results::<methods::receive_results::Owned>(|results, _| {
        let mut frames = results.init_frames(count as u32);
        for i in 0..count {
            frames.set(i as u32, card.first().unwrap_or(&[]));
            card.take();
        }
        Ok(())
    });
    card.refill();
    answered
}

impl ethernet_device::Server for Service {
    fn info(
        &mut self,
        _: &Request,
        _: methods::info_params::Reader,
        mut results: methods::info_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_address(&self.card.address);
        results.set_longest(LONGEST as u32);
        Ok(())
    }

    fn receive(
        &mut self,
        _: &Request,
        _: methods::receive_params::Reader,
        _: methods::receive_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        unreachable!("answered in `answer_waiting`")
    }

    fn send(
        &mut self,
        _: &Request,
        params: methods::send_params::Reader,
        mut results: methods::send_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let frames = params.get_frames()?;
        for frame in frames.iter() {
            if !(1..=LONGEST).contains(&frame?.len()) {
                return Err(Exception::failed("a frame that is empty or too long"));
            }
        }
        let mut taken = 0;
        for frame in frames.iter() {
            if !self.card.send(frame?) {
                break;
            }
            taken += 1;
        }
        self.card.sent();
        results.set_taken(taken);
        Ok(())
    }
}
