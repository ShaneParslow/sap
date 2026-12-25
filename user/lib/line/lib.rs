//! Connections over a serial line: which bytes belong together, on a line that says
//! nothing about it. Whoever is at the other end may be gone in the middle of a message,
//! and somebody else be there; and a real line loses bytes, or changes them.
//!
//! What is sent goes in *frames*. Each has the number of its connection, which the end
//! that opens it chooses at random, its place among the frames sent that way on the
//! connection, a checksum, and a piece of what the connection carries. A frame without
//! any says goodbye, which the other end answers with its own: only then has all that was
//! sent before arrived for certain. The end that others connect to says goodbye to `ALL`
//! when it starts (`begin`): the line doesn't tell them that the one they knew is gone, as
//! after a restart of the machine. On the line there is a zero before and after each
//! frame and none in it (`stuff`), so that a reader that starts anywhere is right again
//! at the next frame.
//!
//! `Decoder` finds the frames in what arrives, and leaves out what isn't one. `Session`
//! is one end of a connection: it makes the frames to send, and checks that none of
//! those that arrive is missing. A missing one ends the connection: nothing is sent
//! again.
//!
//! Both ends use this: sap's bridge (`user/programs/bridge`), and Linux programs
//! (`~/src/sap-linux`). Its tests run on the host
//! (`cargo test -p sap-line --target x86_64-unknown-linux-gnu`).
//!
//! TODO: send again what was lost, before a line that does that carries this.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

#[cfg(test)]
mod tests;

use alloc::vec::Vec;

/// The most bytes of a connection's in one frame.
pub const MAX_PAYLOAD: usize = 4096;

/// Instead of a connection's number: all that there were before.
const ALL: u64 = 0;

/// What a frame has before its payload: its connection, its place, and the checksum of
/// all but itself, each in little-endian order.
const HEADER: usize = 8 + 4 + 4;

/// The most bytes from one zero to the next: a frame, and a byte for every 254 of it.
const MAX_STUFFED: usize = (HEADER + MAX_PAYLOAD) + (HEADER + MAX_PAYLOAD) / 254 + 1;

/// A frame that arrived whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub connection: u64,
    /// How many frames were sent before it, that way on that connection.
    pub place: u32,
    /// None to say that the connection is over.
    pub payload: Vec<u8>,
}

/// Append the frame to `out`, as it is on the line.
fn encode(connection: u64, place: u32, payload: &[u8], out: &mut Vec<u8>) {
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.extend(connection.to_le_bytes());
    frame.extend(place.to_le_bytes());
    let sum = checksum(&[&frame, payload]);
    frame.extend(sum.to_le_bytes());
    frame.extend(payload);

    out.push(0);
    stuff(&frame, out);
    out.push(0);
}

/// The frame in `stuffed`, what is between two zeros; none if it isn't one.
fn decode(stuffed: &[u8]) -> Option<Frame> {
    let frame = unstuff(stuffed)?;
    let (header, payload) = frame.split_at_checked(HEADER)?;
    let (head, sum) = header.split_at(HEADER - size_of::<u32>());
    let (connection, place) = head.split_at(size_of::<u64>());
    if checksum(&[head, payload]).to_le_bytes() != sum {
        return None;
    }
    Some(Frame {
        connection: u64::from_le_bytes(connection.try_into().ok()?),
        place: u32::from_le_bytes(place.try_into().ok()?),
        payload: payload.to_vec(),
    })
}

/// Append `bytes` to `out` without zeros ("consistent overhead byte stuffing", Cheshire
/// and Baker 1997): in runs of up to 254 bytes other than zero, each after a byte that is
/// one more than its length. A run that is shorter stands for a zero after it too, but
/// for the last.
fn stuff(bytes: &[u8], out: &mut Vec<u8>) {
    for part in bytes.split(|&byte| byte == 0) {
        let mut runs = part.chunks(254).peekable();
        if runs.peek().is_none() {
            out.push(1);
        }
        while let Some(run) = runs.next() {
            out.push(run.len() as u8 + 1);
            out.extend(run);
            // A full one says nothing of a zero, so there has to be another.
            if run.len() == 254 && runs.peek().is_none() {
                out.push(1);
            }
        }
    }
}

/// The bytes that `stuff` made `stuffed` of; none if it can't have.
fn unstuff(stuffed: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(stuffed.len());
    let mut rest = stuffed;
    while let Some((&code, after)) = rest.split_first() {
        let length = usize::from(code).checked_sub(1)?;
        let (run, after) = after.split_at_checked(length)?;
        bytes.extend(run);
        rest = after;
        if length < 254 && !rest.is_empty() {
            bytes.push(0);
        }
    }
    Some(bytes)
}

/// The CRC-32 of `parts`, one after the other, as Ethernet and zip have it.
fn checksum(parts: &[&[u8]]) -> u32 {
    let mut sum = !0;
    for &byte in parts.iter().copied().flatten() {
        sum ^= u32::from(byte);
        for _ in 0..8 {
            let is_odd = sum & 1 != 0;
            sum = sum >> 1 ^ if is_odd { 0xedb8_8320 } else { 0 };
        }
    }
    !sum
}

/// Finds the frames in the bytes of a line.
#[derive(Default)]
pub struct Decoder {
    /// What arrived since the last zero; no more than a frame can have.
    stuffed: Vec<u8>,
    /// There was more, so this isn't one.
    is_too_long: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take `bytes`, the next of the line: the frames that are complete with them.
    pub fn take(&mut self, bytes: &[u8]) -> Vec<Frame> {
        let mut frames = Vec::new();
        for part in bytes.split_inclusive(|&byte| byte == 0) {
            let (part, is_end) = match part.split_last() {
                Some((0, part)) => (part, true),
                _ => (part, false),
            };
            if self.stuffed.len() + part.len() > MAX_STUFFED {
                self.is_too_long = true;
                self.stuffed.clear();
            }
            if !self.is_too_long {
                self.stuffed.extend(part);
            }

            if is_end {
                frames.extend(decode(&self.stuffed));
                self.stuffed.clear();
                self.is_too_long = false;
            }
        }
        frames
    }
}

/// What the end that others connect to sends when it starts: it knows of no connection, so
/// those that there were are over.
pub fn begin() -> Vec<u8> {
    let mut out = Vec::new();
    encode(ALL, 0, &[], &mut out);
    out
}

/// Why a connection can't go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other end said goodbye.
    Ended,
    /// Something that it sent didn't arrive.
    Lost,
}

/// One end of a connection.
#[derive(Debug)]
pub struct Session {
    connection: u64,
    /// How many frames were sent, and how many arrived.
    sent: u32,
    received: u32,
}

impl Session {
    /// The end that opens a connection, with a number that no other on the line has had:
    /// chosen at random, and not 0.
    pub fn open(connection: u64) -> Self {
        Session {
            connection,
            sent: 0,
            received: 0,
        }
    }

    /// The other end of the connection that `frame` opens, if it opens one: the frame is
    /// to be given to `receive` then.
    pub fn accept(frame: &Frame) -> Option<Self> {
        let opens = frame.connection != ALL && frame.place == 0 && !frame.payload.is_empty();
        opens.then(|| Session::open(frame.connection))
    }

    /// What to send for `frame`, which is of no connection that there is: a goodbye, so
    /// that the other end doesn't wait for more. Nothing if it is one itself.
    pub fn refuse(frame: &Frame) -> Vec<u8> {
        if frame.payload.is_empty() {
            return Vec::new();
        }
        Session::open(frame.connection).end()
    }

    /// The connection's number, which its frames have.
    pub fn connection(&self) -> u64 {
        self.connection
    }

    /// Whether `frame` is of this connection, or of all that there were and this is one.
    /// While nothing has arrived on it, it isn't: the other end may only be starting, and
    /// find what opens this one next.
    pub fn has(&self, frame: &Frame) -> bool {
        frame.connection == self.connection || (frame.connection == ALL && self.received > 0)
    }

    /// The bytes that `frame` brings, the next of this connection.
    pub fn receive(&mut self, frame: Frame) -> Result<Vec<u8>, Error> {
        if frame.connection == ALL {
            return Err(Error::Ended);
        }
        if frame.place != self.received {
            return Err(Error::Lost);
        }
        self.received = self.received.wrapping_add(1);
        match frame.payload.is_empty() {
            true => Err(Error::Ended),
            false => Ok(frame.payload),
        }
    }

    /// What to send over the line for `bytes`.
    pub fn send(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for payload in bytes.chunks(MAX_PAYLOAD) {
            self.frame(payload, &mut out);
        }
        out
    }

    /// What to send to say goodbye, after which nothing else is sent.
    pub fn end(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.frame(&[], &mut out);
        out
    }

    fn frame(&mut self, payload: &[u8], out: &mut Vec<u8>) {
        encode(self.connection, self.sent, payload, out);
        self.sent = self.sent.wrapping_add(1);
    }
}
