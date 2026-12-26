//! What all drivers of Ethernet devices have in common: serving the device as an
//! `EthernetDevice` (`interfaces/system/ethernet.capnp`). A driver has a `Card`, which talks
//! to its device; `serve` is the server around it.
//!
//! A `receive` that finds nothing is answered later, when the device interrupts. Nothing
//! here waits for the device. When that breaks, so does the driver (`Card::look`): its
//! supervisor starts it again, which resets the device.

#![no_std]

extern crate alloc;

use alloc::vec;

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
use sap_rt::println;
use sap_rt::slots::{self, OwnedSlot, slot};
use sap_rt::timers::Timer;

/// The longest frame, with its own header of 14 bytes.
pub const LONGEST: usize = 1514;

/// How many objects a client may use on its channel: the device, and it may bring that more
/// than once.
const OBJECTS: usize = 2;

/// An Ethernet device that has started, as its driver talks to it. It keeps a few frames
/// that arrived until they are taken, and drops others.
pub trait Card {
    /// The device's Ethernet address.
    fn address(&self) -> [u8; 6];

    /// Look at what the device did, which it interrupts for when a frame arrives, and have it
    /// interrupt again for what it does from here on.
    ///
    /// Panics if it broke. The driver is started again then, which resets it.
    fn look(&mut self);

    /// The lengths of the frames that have arrived, the first one first: 1 to `LONGEST`.
    fn arrived(&self) -> impl ExactSizeIterator<Item = usize>;

    /// The first of the frames that have arrived, if there is one.
    fn first(&self) -> Option<&[u8]>;

    /// The first of the frames that have arrived isn't needed any more.
    fn take(&mut self);

    /// Some frames were taken, for now: the device may have their places again.
    fn refill(&mut self);

    /// Send `frame`, of 1 to `LONGEST` bytes: whether there is room for it. The device may
    /// hear of it only by `sent`.
    fn send(&mut self, frame: &[u8]) -> bool;

    /// Tell the device that there are frames to send.
    fn sent(&mut self);
}

/// The channels of a driver's clients, and what the interrupts of its device are to signal,
/// which wakes the driver as they do.
pub struct Signals {
    channels: Acceptor,
    /// The program's notification.
    own: OwnedSlot,
    pub interrupted: usize,
}

impl Signals {
    /// Panics if there is no memory for them: nothing works without.
    pub fn new() -> Self {
        let mut channels = Acceptor::new(OBJECTS);
        let own = channels.notification();
        let own = own.expect("ethernet: its notification");
        let interrupted = slots::alloc().expect("ethernet: a slot");
        slot(interrupted)
            .mint_from(slot(own.number()), rights::WRITE, signal::OWN)
            .expect("ethernet: a signal for interrupts");
        Signals {
            channels,
            own,
            interrupted,
        }
    }

    /// A timer that wakes the driver too, which then looks at its device (`Card::look`).
    ///
    /// Panics if there is no memory for it.
    pub fn timer(&self) -> Timer {
        let timer = Timer::new(self.own.number(), signal::OWN);
        timer.expect("ethernet: a timer")
    }
}

/// Serve `card`, whose interrupts signal `signals`, to those who call at `endpoint`, for as
/// long as the program runs.
pub fn serve(card: impl Card, signals: Signals, endpoint: usize) -> ! {
    let [a, b, c, d, e, f] = card.address();
    println!("an Ethernet device with address {a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}");

    let mut channels = signals.channels;
    let mut service = Service {
        card,
        receiver: None,
        replies: Pool::new(object::REPLY),
    };
    let window = slots::alloc_range(MAX_CAPABILITIES).expect("ethernet: slots");
    let listener = Listener {
        endpoint,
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
    panic!("ethernet: receive: {error:?}");
}

/// The device, as every client has it.
struct Service<C> {
    card: C,
    /// The call that waits for a frame to arrive.
    receiver: Option<Waiting>,
    replies: Pool,
}

impl<C: Card> Serve for Service<C> {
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
        self.replies.take().expect("ethernet: a reply object")
    }
}

/// Answer a `receive` with the frames that have arrived at `card`, as many as fit.
fn give_frames(card: &mut impl Card, answer: Answer<'_>) -> Answered {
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

impl<C: Card> ethernet_device::Server for Service<C> {
    fn info(
        &mut self,
        _: &Request,
        _: methods::info_params::Reader,
        mut results: methods::info_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_address(&self.card.address());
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
