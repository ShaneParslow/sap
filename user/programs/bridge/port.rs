//! The serial port (`interfaces/system/serial.capnp`): carries bytes both ways, whoever's
//! they are (`transports` tells). As `sockets`, it never waits for the port's driver, which
//! in turn may wait for the other end to take what is written.

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::serial_port::Client;
use sap_interfaces::serial_capnp::serial_port::{read_results, write_results};
use sap_rpc::{Asker, CALL_WORDS, Error, Import, Question};
use sap_rt::channels::MAX_ANSWER;
use sap_rt::println;

use crate::sockets::{MAX_UNSENT, unless_full};

/// The most bytes one call writes: what is left of the longest besides its own words, and the
/// params' pointer.
const MAX_WRITE: usize = (MAX_ANSWER - CALL_WORDS - 1) * size_of::<u64>();

/// A channel to the port's driver, and what is on its way there.
pub struct Port<'b> {
    asker: Asker<'b>,
    port: Import,
    reading: Option<Question<read_results::Owned>>,
    /// And how many of the first bytes of `unsent` it writes.
    writing: Option<(Question<write_results::Owned>, usize)>,
    unsent: VecDeque<u8>,
    /// Whether something was thrown away, as too much wasn't taken.
    has_lost: bool,
    /// Memory for a call or an answer.
    words: Vec<u64>,
}

impl<'b> Port<'b> {
    /// The object `port` of the driver at the other end of `asker`.
    pub fn new(asker: Asker<'b>, port: Import) -> Self {
        Port {
            asker,
            port,
            reading: None,
            writing: None,
            unsent: VecDeque::new(),
            has_lost: false,
            words: vec![0; MAX_ANSWER],
        }
    }

    /// Whether there is nothing to do here before the thread sleeps (`Asker::sleeps`).
    pub fn sleeps(&mut self) -> bool {
        self.asker.sleeps()
    }

    pub fn woke(&mut self, signals: u64) {
        self.asker.woke(signals);
    }

    /// Take the driver's answers: the next bytes that came from the other end. An error means
    /// that the driver is gone.
    pub fn take(&mut self) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        while let Some(arrival) = self.asker.next(&mut self.words)? {
            if let Some(question) = self.reading.take_if(|asked| arrival.answers(asked)) {
                let reply = arrival.results(question)?;
                let data = reply.get()?.get_data();
                bytes.extend(data.map_err(|_| Error::Malformed)?);
            } else if let Some((question, length)) =
                self.writing.take_if(|(asked, _)| arrival.answers(asked))
            {
                arrival.results(question)?;
                self.unsent.drain(..length.min(self.unsent.len()));
            }
        }
        Ok(bytes)
    }

    /// Send `bytes`, whole frames, after all else. If the other end hasn't taken what was sent
    /// before, and that is too much, all of it is thrown away.
    pub fn send(&mut self, bytes: &[u8]) {
        if self.unsent.len() + bytes.len() > MAX_UNSENT {
            println!("whoever is on the line doesn't read");
            // But for what the driver has already.
            let given = self.writing.as_ref().map_or(0, |&(_, length)| length);
            self.unsent.truncate(given);
            self.has_lost = true;
            return;
        }
        self.unsent.extend(bytes);
    }

    /// Whether something was thrown away since this was asked last.
    pub fn has_lost(&mut self) -> bool {
        core::mem::take(&mut self.has_lost)
    }

    /// Ask the driver for the next bytes, and to write those that there are, unless it was
    /// asked and hasn't answered yet.
    pub fn go_on(&mut self) -> Result<(), Error> {
        let mut client = Client(self.asker.object(&self.port));
        if self.reading.is_none() {
            let asked = client.start_read(&mut self.words, |_, _| ());
            self.reading = unless_full(asked)?;
        }
        if self.writing.is_none() && !self.unsent.is_empty() {
            let bytes = &self.unsent.make_contiguous()[..];
            let bytes = &bytes[..bytes.len().min(MAX_WRITE)];
            let asked = client.start_write(&mut self.words, |mut params, _| {
                params.set_data(bytes);
            });
            self.writing = unless_full(asked)?.map(|question| (question, bytes.len()));
        }
        Ok(())
    }
}
