//! The Ethernet device that the network is reached through
//! (`interfaces/system/ethernet.capnp`): frames that arrived and frames to send, and the
//! calls that carry them, of which none is waited for (`sap_rpc::Asker`). To `smoltcp`,
//! which makes and reads the frames, it is a `Device`.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::ethernet_capnp::ethernet_device::{receive_results, send_results};
use sap_interfaces::rpc::ethernet_device::Client;
use sap_rpc::{Asker, CALL_WORDS, Error, Import, Question, Window};
use sap_rt::channels::{self, MAX_ANSWER, Room};
use sap_rt::endpoint::Give;
use sap_rt::println;
use sap_rt::slots::OwnedSlot;
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::time::Instant;

/// How many frames may wait to be sent. While there are as many, `smoltcp` keeps what it
/// has.
const MOST: usize = 32;

/// A channel to the device's driver, and what is on its way there and back. The driver may be
/// started again, after a failure: what was on its way is lost then, as frames may be on any
/// network, and the link goes on with the new one.
pub struct Link<'b> {
    /// Where the channel is, and the capability to the device that it is for.
    room: &'b Room,
    server: OwnedSlot,
    /// The channel, and the device on it. None only while there is no driver.
    channel: Option<(Asker<'b>, Import)>,
    /// Frames, the first one first.
    arrived: VecDeque<Vec<u8>>,
    leaving: VecDeque<Vec<u8>>,
    /// The longest frame that the device takes.
    longest: usize,
    /// The calls that weren't answered yet. One to send at a time keeps the frames in order,
    /// when the device doesn't take them all: how many of the first of `leaving` it has.
    receiving: Option<Question<receive_results::Owned>>,
    sending: Option<(Question<send_results::Owned>, usize)>,
    /// Memory for a call or an answer.
    words: Vec<u64>,
}

impl<'b> Link<'b> {
    /// To the device at the capability `server`, whose longest frame is `longest`, by a channel
    /// in the only place of `room`, which receives into `buffer`.
    pub fn new(
        room: &'b Room,
        server: OwnedSlot,
        longest: usize,
        buffer: &'b mut [u64],
    ) -> Result<Self, OpenError> {
        let mut link = Link {
            room,
            server,
            channel: None,
            arrived: VecDeque::new(),
            leaving: VecDeque::new(),
            longest,
            receiving: None,
            sending: None,
            words: vec![0; MAX_ANSWER + 32],
        };
        link.open(buffer)?;
        Ok(link)
    }

    /// Open the channel, once the driver runs.
    ///
    /// TODO: go on without waiting for it, so that a driver that fails again and again, after
    /// longer and longer pauses, doesn't keep clients waiting for calls that need no device.
    fn open(&mut self, buffer: &'b mut [u64]) -> Result<(), OpenError> {
        let server = self.server.number();
        let mut asker = self.room.open_asker(0, server, Window::NONE, buffer)?;
        let device = asker.adopt(Give::copy(server), &mut self.words);
        self.channel = Some((asker, device.map_err(OpenError::Driver)?));
        Ok(())
    }

    /// The driver is gone: go on with the next one.
    fn open_again(&mut self) -> Result<(), OpenError> {
        println!("the device's driver ended, so frames were lost");
        self.receiving = None;
        self.sending = None;
        match self.channel.take() {
            Some((asker, _)) => self.open(asker.into_buffer()),
            None => Ok(()),
        }
    }

    /// Whether there is nothing to do here before the thread sleeps (`Asker::sleeps`).
    pub fn sleeps(&mut self) -> bool {
        let channel = self.channel.as_mut();
        channel.is_none_or(|(asker, _)| asker.sleeps())
    }

    pub fn woke(&mut self, signals: u64) {
        if let Some((asker, _)) = &mut self.channel {
            asker.woke(signals);
        }
    }

    /// Take the driver's answers: the frames that arrived, and which were sent. An error
    /// means that there is no driver any more, or that the device doesn't work.
    pub fn take(&mut self) -> Result<(), OpenError> {
        match self.take_answers() {
            Err(Error::Closed) => self.open_again(),
            taken => taken.map_err(OpenError::Driver),
        }
    }

    /// Ask the driver for the next frames, and to send those that there are, unless it was
    /// asked and hasn't answered yet. Errors are as from `take`.
    pub fn ask(&mut self) -> Result<(), OpenError> {
        if let Err(Error::Closed) = self.start_calls() {
            self.open_again()?;
        }
        self.start_calls().map_err(OpenError::Driver)
    }

    /// `take`, from the driver that there is.
    fn take_answers(&mut self) -> Result<(), Error> {
        let (asker, _) = self.channel.as_mut().ok_or(Error::Closed)?;
        while let Some(arrival) = asker.next(&mut self.words)? {
            if let Some(question) = self.receiving.take_if(|asked| arrival.answers(asked)) {
                let reply = arrival.results(question)?;
                let frames = reply.get()?.get_frames();
                for frame in frames.map_err(|_| Error::Malformed)?.iter() {
                    let frame = frame.map_err(|_| Error::Malformed)?;
                    self.arrived.push_back(frame.to_vec());
                }
            } else if let Some((question, count)) =
                self.sending.take_if(|(asked, _)| arrival.answers(asked))
            {
                let taken = arrival.results(question)?.get()?.get_taken() as usize;
                self.leaving.drain(..taken.min(count));
            }
        }
        Ok(())
    }

    /// `ask`, of the driver that there is.
    fn start_calls(&mut self) -> Result<(), Error> {
        let (asker, device) = self.channel.as_mut().ok_or(Error::Closed)?;
        let words = &mut self.words;
        if self.receiving.is_none() {
            let asked = Client(asker.object(device)).start_receive(words, |_, _| ());
            self.receiving = unless_full(asked)?;
        }

        let count = fitting(&self.leaving);
        if self.sending.is_none() && count > 0 {
            let asked = Client(asker.object(device)).start_send(words, |params, _| {
                let mut frames = params.init_frames(count as u32);
                for (i, frame) in self.leaving.iter().take(count).enumerate() {
                    frames.set(i as u32, frame);
                }
            });
            self.sending = unless_full(asked)?.map(|question| (question, count));
        }
        Ok(())
    }

    /// Whether as many frames wait to be sent as may.
    pub fn is_full(&self) -> bool {
        self.leaving.len() >= MOST
    }
}

/// Why there is no channel to the driver.
#[derive(Debug)]
#[allow(dead_code, reason = "read by the panic message")]
pub enum OpenError {
    Channel(channels::Error),
    /// It doesn't do as it should.
    Driver(Error),
}

impl From<channels::Error> for OpenError {
    fn from(error: channels::Error) -> Self {
        OpenError::Channel(error)
    }
}

/// How many of the first of `frames` one call has room for.
fn fitting(frames: &VecDeque<Vec<u8>>) -> usize {
    // Besides the frames: the call's own words, the params, and the list's pointer.
    let mut room = MAX_ANSWER - CALL_WORDS - 2;
    let fits = |frame: &&Vec<u8>| {
        // The frame, and where it is.
        let words = frame.len().div_ceil(size_of::<u64>()) + 1;
        let fits = words <= room;
        room -= if fits { words } else { 0 };
        fits
    };
    frames.iter().take_while(fits).count()
}

/// None if the driver had no room for a call, which is made again when it has.
fn unless_full<Q>(asked: Result<Q, Error>) -> Result<Option<Q>, Error> {
    match asked {
        Ok(question) => Ok(Some(question)),
        Err(Error::NoRoom) => Ok(None),
        Err(error) => Err(error),
    }
}

impl Device for Link<'_> {
    type RxToken<'a>
        = Arrived
    where
        Self: 'a;
    type TxToken<'a>
        = Leaving<'a>
    where
        Self: 'a;

    fn receive(&mut self, _: Instant) -> Option<(Arrived, Leaving<'_>)> {
        // The token to send with is for an answer: one more than `MOST`, if need be.
        let frame = self.arrived.pop_front()?;
        Some((Arrived(frame), Leaving(&mut self.leaving)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Leaving<'_>> {
        (!self.is_full()).then_some(Leaving(&mut self.leaving))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = self.longest;
        capabilities
    }
}

/// A frame that arrived.
pub struct Arrived(Vec<u8>);

impl phy::RxToken for Arrived {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, read: F) -> R {
        read(&self.0)
    }
}

/// Where a frame to send goes.
pub struct Leaving<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::TxToken for Leaving<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, length: usize, write: F) -> R {
        let mut frame = vec![0; length];
        let result = write(&mut frame);
        self.0.push_back(frame);
        result
    }
}
