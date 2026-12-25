//! Encrypted connections between two machines that know each other by their public keys,
//! over anything that carries bytes in order: a serial line (`sap-line`), later TCP. What
//! carries them needn't be trusted: whoever is in between can read nothing, change
//! nothing unnoticed, and pass for nobody. It can end a connection at any time, and see
//! when how much is sent.
//!
//! This is the Noise protocol `Noise_XX_25519_ChaChaPoly_BLAKE2s`
//! (<https://noiseprotocol.org/noise.html>), by the crate `snow`. In the *handshake*, three
//! messages, each end shows the other its public key and proves that it has the private
//! one. All after that is encrypted with keys that only the two have, and that are gone
//! when the connection is: whoever learns a machine's private key later can't read what was
//! sent before.
//!
//! On the wire, the end that connects first says `PREAMBLE`. Then come *records*, both
//! ways: a length of 2 bytes, little-endian, and as many bytes of one Noise message.
//!
//! `Secure` is one end, and does no I/O: it takes what arrives, and says what is to be
//! sent. Who may do what is not its business: it says whose key the other end has
//! (`Secure::other`). sap's bridge uses this (`user/programs/bridge`), and Linux programs
//! (`~/src/sap-linux`). Its tests run on the host
//! (`cargo test -p sap-secure --target x86_64-unknown-linux-gnu`).
//!
//! TODO: have the private key stay with a program of its own, which only computes with it
//! (`snow` can take that), once other programs than the bridge use the machine's key.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod key;
#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::mem;

use snow::params::NoiseParams;
use snow::{Builder, HandshakeState, TransportState};

pub use key::{KeyPair, NotAKey, PublicKey};

use key::{Once, Resolver};

/// What the end that connects says first: the protocol and its version. Both ends' proofs
/// cover it.
const PREAMBLE: &[u8] = b"sap-secure 1\n";

const PROTOCOL: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// The longest Noise message, and what one has besides what is encrypted in it.
const MAX_MESSAGE: usize = 65535;
const TAG: usize = 16;

/// The most bytes that one record carries.
const MAX_CONTENT: usize = MAX_MESSAGE - TAG;

/// The bytes of a record before its message.
const LENGTH: usize = 2;

/// The longest message of a handshake: two keys, each at most with a tag, and one more tag.
const MAX_HANDSHAKE: usize = 2 * (32 + TAG) + TAG;

/// Why a connection can't go on. It is over then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other end doesn't speak this protocol, or another version.
    OtherProtocol,
    /// Something isn't as the other end sent it, or the other end isn't who it says.
    Forged,
    /// The other end has another key than the one asked for.
    OtherKey(PublicKey),
    /// It ended before, by one of the others.
    Ended,
}

/// One end of a connection.
pub struct Secure {
    state: State,
    /// What arrived and isn't a whole record yet.
    input: Vec<u8>,
    /// What is to be sent.
    output: Vec<u8>,
    /// What was to be sent before the handshake was done.
    waiting: Vec<u8>,
    /// Whose key the other end must have, if that matters here.
    expected: Option<PublicKey>,
}

enum State {
    /// The end that was connected to waits for the preamble.
    Preamble(Box<HandshakeState>),
    Handshake(Box<HandshakeState>),
    /// The handshake is done, with the end that has this key.
    Open(Box<TransportState>, PublicKey),
    Ended,
}

impl Secure {
    /// The end that connects, as the machine with `key`, to the one with the key `expected`.
    /// Without that, whoever answers is it, and the caller has to look who that is
    /// (`other`) before it trusts what arrives. `random` is 32 bytes that nobody else knows
    /// and that are used for nothing else.
    pub fn connect(key: &KeyPair, expected: Option<PublicKey>, random: [u8; 32]) -> Self {
        let mut handshake = builder(key, random)
            .build_initiator()
            .expect("the protocol is one that snow has");
        let mut secure = Secure::new(State::Ended, expected);
        secure.output.extend(PREAMBLE);
        secure.shake(&mut handshake);
        secure.state = State::Handshake(Box::new(handshake));
        secure
    }

    /// The end that is connected to, as the machine with `key`. `random` is as for
    /// `connect`.
    pub fn accept(key: &KeyPair, random: [u8; 32]) -> Self {
        let handshake = builder(key, random)
            .build_responder()
            .expect("the protocol is one that snow has");
        Secure::new(State::Preamble(Box::new(handshake)), None)
    }

    fn new(state: State, expected: Option<PublicKey>) -> Self {
        Secure {
            state,
            input: Vec::new(),
            output: Vec::new(),
            waiting: Vec::new(),
            expected,
        }
    }

    /// Whose key the other end has, once it has proved that.
    pub fn other(&self) -> Option<PublicKey> {
        match &self.state {
            State::Open(_, other) => Some(*other),
            _ => None,
        }
    }

    /// Take `bytes`, the next that arrived: what the other end sent with them, which it is
    /// certain to have, as `other` says who that is by then. There may be something to
    /// send after it (`take_output`).
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        self.input.extend(bytes);
        let mut content = Vec::new();
        let received = self.receive_records(&mut content);
        if received.is_err() {
            self.state = State::Ended;
            self.input = Vec::new();
            self.waiting = Vec::new();
        }
        received.map(|()| content)
    }

    /// Act on the records that are complete in `input`, appending to `content` what they
    /// carry.
    fn receive_records(&mut self, content: &mut Vec<u8>) -> Result<(), Error> {
        if let State::Ended = self.state {
            return Err(Error::Ended);
        }
        if !self.receive_preamble()? {
            return Ok(());
        }

        // Most often there is none yet, and then this must cost nothing, or an end that
        // sends single bytes would have this one copy a record for each.
        if split_record(&self.input).is_none() {
            return Ok(());
        }
        let input = mem::take(&mut self.input);
        let mut rest = &input[..];
        while let Some((record, after)) = split_record(rest) {
            rest = after;
            self.receive_record(record, content)?;
        }
        self.input = rest.to_vec();
        Ok(())
    }

    /// Whether the preamble is there, if one has to be.
    fn receive_preamble(&mut self) -> Result<bool, Error> {
        if !matches!(self.state, State::Preamble(_)) {
            return Ok(true);
        }

        let length = self.input.len().min(PREAMBLE.len());
        if self.input[..length] != PREAMBLE[..length] {
            return Err(Error::OtherProtocol);
        }
        if length < PREAMBLE.len() {
            return Ok(false);
        }
        self.input.drain(..length);
        self.state = match mem::replace(&mut self.state, State::Ended) {
            State::Preamble(handshake) => State::Handshake(handshake),
            state => state,
        };
        Ok(true)
    }

    /// Act on the Noise message `record`.
    fn receive_record(&mut self, record: &[u8], content: &mut Vec<u8>) -> Result<(), Error> {
        match mem::replace(&mut self.state, State::Ended) {
            State::Handshake(mut handshake) => {
                // It carries nothing but the handshake.
                let mut nothing = [0; MAX_HANDSHAKE];
                let read = handshake.read_message(record, &mut nothing);
                if read != Ok(0) {
                    return Err(Error::Forged);
                }
                self.check_other(&handshake)?;
                if !handshake.is_handshake_finished() {
                    // They take turns.
                    self.shake(&mut handshake);
                }
                self.state = State::Handshake(handshake);
                self.open()
            }

            State::Open(mut transport, other) => {
                let start = content.len();
                content.resize(start + record.len(), 0);
                let read = transport.read_message(record, &mut content[start..]);
                let length = read.map_err(|_| Error::Forged)?;
                content.truncate(start + length);
                self.state = State::Open(transport, other);
                Ok(())
            }

            State::Preamble(_) | State::Ended => Err(Error::Ended),
        }
    }

    /// Whether the other end, if `handshake` says who it is by now, is the one to be there.
    fn check_other(&self, handshake: &HandshakeState) -> Result<(), Error> {
        match (self.expected, key::of_other(handshake)) {
            (Some(expected), Some(other)) if other != expected => Err(Error::OtherKey(other)),
            _ => Ok(()),
        }
    }

    /// Send the next message of `handshake`, whose turn it is.
    fn shake(&mut self, handshake: &mut HandshakeState) {
        let mut message = [0; MAX_HANDSHAKE];
        let written = handshake.write_message(&[], &mut message);
        let length = written.expect("a message of the handshake");
        self.send_record(&message[..length]);
    }

    /// If the handshake is done, what is sent now is encrypted, first what waited for that.
    fn open(&mut self) -> Result<(), Error> {
        let handshake = match mem::replace(&mut self.state, State::Ended) {
            State::Handshake(handshake) if handshake.is_handshake_finished() => handshake,
            state => {
                self.state = state;
                return Ok(());
            }
        };
        let other = key::of_other(&handshake).ok_or(Error::Forged)?;
        let transport = handshake.into_transport_mode();
        let transport = transport.map_err(|_| Error::Forged)?;
        self.state = State::Open(Box::new(transport), other);

        let waiting = mem::take(&mut self.waiting);
        self.send(&waiting);
        Ok(())
    }

    /// Send `bytes` to the other end, once the handshake is done. Nothing goes any more
    /// after the connection has ended.
    pub fn send(&mut self, bytes: &[u8]) {
        let transport = match &mut self.state {
            State::Open(transport, _) => transport,
            State::Preamble(_) | State::Handshake(_) => return self.waiting.extend(bytes),
            State::Ended => return,
        };

        let mut records = Vec::with_capacity(bytes.len() + LENGTH + TAG);
        for content in bytes.chunks(MAX_CONTENT) {
            let mut message = vec![0; content.len() + TAG];
            let written = transport.write_message(content, &mut message);
            let length = written.expect("a message that isn't too long");
            append_record(&mut records, &message[..length]);
        }
        self.output.extend(records);
    }

    fn send_record(&mut self, message: &[u8]) {
        append_record(&mut self.output, message);
    }

    /// What is to be sent, which is only said once.
    pub fn take_output(&mut self) -> Vec<u8> {
        mem::take(&mut self.output)
    }
}

/// What `connect` and `accept` have in common.
fn builder(key: &KeyPair, random: [u8; 32]) -> Builder<'_> {
    let params: NoiseParams = PROTOCOL.parse().expect("a Noise protocol's name");
    let builder = Builder::with_resolver(params, Box::new(Resolver(Once::new(random))));
    let builder = builder.local_private_key(key.private());
    let builder = builder.and_then(|builder| builder.prologue(PREAMBLE));
    builder.expect("a key of the right length")
}

fn append_record(out: &mut Vec<u8>, message: &[u8]) {
    let length = u16::try_from(message.len()).expect("a Noise message isn't longer");
    out.extend(length.to_le_bytes());
    out.extend(message);
}

/// The first record's message in `bytes`, and what is after it; none if it isn't complete.
fn split_record(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = bytes.split_first_chunk::<LENGTH>()?;
    rest.split_at_checked(u16::from_le_bytes(*length).into())
}
