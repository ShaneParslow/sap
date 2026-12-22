//! Channels: a two-way connection between two processes that don't trust
//! each other, carrying messages of any length (the transport contract of
//! design/boundary.md in sap-docs). This is all a program sees of how bytes
//! move: the rings underneath (`sap-ring`), pieces, doorbells and sleeping
//! are this crate's, so any of it can change without its callers.
//!
//! What a channel promises, whatever the message's length:
//! - **By value.** The sender may reuse its memory when `send` returns. The
//!   receiver reads a private copy, which nothing can change.
//! - **In order.** Messages arrive in the order they were sent, each whole.
//! - **Bounded.** A channel uses the memory its owner gives it and no more. A
//!   message longer than that arrives as its kind and id, without a body.
//! - **It ends one way.** When the other process is gone, what it had sent
//!   whole still arrives, then `receive` says `Error::Closed`; `send` says so
//!   as soon as this end has noticed. If the other process breaks the rules
//!   of the rings, every call from then on says `Error::Corrupt`.
//!
//! What it doesn't promise: that a message sent was received (only an answer
//! says that), or that the other side is quick, or answers at all.
//! TODO: give up at a deadline, once the kernel has timeouts.
//!
//! **Setting one up** is the work of whoever starts the two processes, and
//! is described by `End`. It also reports a death: a notification can't tell
//! that nobody is left to signal it, so whoever hears that a process ended
//! signals the other end's notification with the badge `signal::HANG_UP`.
//! TODO: the supervisor does this, when it makes channels between components
//! (M6).
//!
//! **How a message travels.** One of up to half the ring is one record of the
//! ring. A longer one is cut into pieces, records in a row with its kind and
//! id, all but the last marked `MORE`: the receiver takes the first ones
//! while the sender writes the next.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod inbox;

use sap_ring::{Consumer, Layout, Producer};
use sap_sys::notification;

use inbox::Inbox;

/// Badges to signal an end's notification with, each a bit.
pub mod signal {
    /// The other end's process, that there is something to look at.
    pub const DOORBELL: usize = 1 << 0;
    /// Whoever set the channel up, that the other end's process is gone.
    pub const HANG_UP: usize = 1 << 1;
}

/// The bit of a record's kind that says that more of the message follows.
pub const MORE: u32 = 1 << 31;

/// How many times a receiver looks for a message before it sleeps.
/// TODO: none on a machine with one hart, where the sender can't run
/// meanwhile, once the startup record says how many there are.
const SPINS: usize = 64;

/// One end of a channel, as its process holds it: two rings mapped in its
/// address space, and two notification capabilities.
#[derive(Clone, Copy, Debug)]
pub struct End {
    /// The ring this end reads.
    pub inbound: Layout,
    /// The ring this end writes.
    pub outbound: Layout,
    /// Signals the other end's notification, with `signal::DOORBELL`.
    pub doorbell: usize,
    /// This end's own notification, to wait on.
    pub notification: usize,
}

/// A message received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'a> {
    /// What the message is, as its sender says: never 0, and less than `MORE`.
    pub kind: u32,
    /// Chosen by the sender, for example to match an answer to a request.
    pub id: u64,
    /// Its bytes, starting on a word boundary, as Cap'n Proto needs. `None` if
    /// it was longer than the channel's buffer: it was dropped.
    pub body: Option<&'a [u8]>,
}

/// Why a channel no longer works. It never does again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other end's process is gone.
    Closed,
    /// The other end broke the rules: it published something that isn't a
    /// record, or pieces that don't make a message.
    Corrupt,
}

/// One end of a channel.
pub struct Channel<'b> {
    outbound: Producer,
    inbound: Consumer,
    notification: usize,
    inbox: Inbox<'b>,
    /// Whether a signal said that the other end's process is gone.
    hung_up: bool,
    /// How often this end slept, waiting for a message or for room.
    pub sleeps: usize,
}

impl<'b> Channel<'b> {
    /// The end `end` describes, receiving into `buffer`: the longest message
    /// it takes is as long as that.
    ///
    /// # Safety
    /// Both rings must be mapped for as long as the channel is used, with the
    /// rights `Producer::new` and `Consumer::new` ask for, and used by no
    /// other channel.
    pub unsafe fn new(end: End, buffer: &'b mut [u64]) -> Self {
        // SAFETY: the caller's guarantee.
        let (outbound, inbound) = unsafe {
            (
                Producer::new(end.outbound, end.doorbell),
                Consumer::new(end.inbound, end.doorbell),
            )
        };
        Channel {
            outbound,
            inbound,
            notification: end.notification,
            inbox: Inbox::new(buffer),
            hung_up: false,
            sleeps: 0,
        }
    }

    /// Send a message, waiting while the ring lacks room for it. `kind` is
    /// not 0, and less than `MORE`.
    ///
    /// It doesn't receive while it waits. If both ends send this way at the
    /// same time, each more than the ring holds, both wait forever; an end
    /// that can't rule that out uses `send_receiving`.
    pub fn send(&mut self, kind: u32, id: u64, body: &[u8]) -> Result<(), Error> {
        self.send_pieces(kind, id, body, None)
    }

    /// Send a message, and hand each message that arrives while the ring
    /// lacks room for it to `arrived`, so two ends can send to each other at
    /// the same time.
    pub fn send_receiving(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        mut arrived: impl FnMut(Message),
    ) -> Result<(), Error> {
        self.send_pieces(kind, id, body, Some(&mut arrived))
    }

    fn send_pieces(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        mut arrived: Option<&mut dyn FnMut(Message)>,
    ) -> Result<(), Error> {
        assert!(kind != 0 && kind < MORE, "channel: a kind out of range");
        self.inbox.check()?;
        if self.hung_up {
            return Err(Error::Closed);
        }

        let longest = self.outbound.max_body();
        let mut rest = body;
        loop {
            let (piece, after) = rest.split_at(rest.len().min(longest));
            let more = if after.is_empty() { 0 } else { MORE };
            while !self.outbound.try_send(kind | more, id, piece) {
                self.wait_for_room(piece.len(), &mut arrived)?;
            }
            if after.is_empty() {
                return Ok(());
            }
            rest = after;
        }
    }

    /// Wait until there may be room to send a record of `len` bytes, or, with
    /// `arrived`, until something arrived, and take that in.
    fn wait_for_room(
        &mut self,
        len: usize,
        arrived: &mut Option<&mut dyn FnMut(Message)>,
    ) -> Result<(), Error> {
        if let Some(arrived) = arrived
            && self.inbox.take(&mut self.inbound)?
        {
            if let Some(message) = self.inbox.deliver() {
                arrived(message);
            }
            return Ok(());
        }
        if self.hung_up {
            return Err(Error::Closed);
        }
        self.sleep(Some(len), arrived.is_some());
        Ok(())
    }

    /// Receive the next message, waiting for it.
    pub fn receive(&mut self) -> Result<Message<'_>, Error> {
        while !self.inbox.is_ready() {
            if self.inbox.take(&mut self.inbound)? {
                continue;
            }
            if self.hung_up {
                return Err(Error::Closed);
            }
            if !self.spin() {
                self.sleep(None, true);
            }
        }
        self.inbox.deliver().ok_or(Error::Corrupt)
    }

    /// Receive the next message if it has arrived whole, without waiting.
    /// Doesn't notice by itself that the other end's process is gone.
    pub fn try_receive(&mut self) -> Result<Option<Message<'_>>, Error> {
        // At most what the ring holds at once, in its shortest records, so
        // an end that keeps sending pieces can't keep this one here.
        for _ in 0..self.inbound.max_records() {
            if self.inbox.is_ready() || !self.inbox.take(&mut self.inbound)? {
                break;
            }
        }
        Ok(self.inbox.deliver())
    }

    /// Receive the next message, waiting for it, and lend it to `read`
    /// without copying it, if it came in one piece.
    ///
    /// # Safety
    /// The other end must not write a message after sending it. Only for a
    /// process in the same trust domain.
    pub unsafe fn receive_in_place<R>(
        &mut self,
        read: impl FnOnce(Message) -> R,
    ) -> Result<R, Error> {
        loop {
            let next = self.inbox.peek(&mut self.inbound)?;
            let in_pieces = next.is_some_and(|record| record.kind & MORE != 0);
            if in_pieces || !self.inbox.is_empty() || (next.is_none() && self.hung_up) {
                return self.receive().map(read);
            }
            if next.is_some() {
                break;
            }
            self.sleep(None, true);
        }

        // SAFETY: the caller's guarantee.
        let result = unsafe {
            self.inbound.try_recv_in_place(|record, body| {
                read(Message {
                    kind: record.kind,
                    id: record.id,
                    body: Some(body),
                })
            })
        };
        match result {
            Ok(Some(result)) => Ok(result),
            _ => Err(self.inbox.fail()),
        }
    }

    /// Look for a record a few times: whether one came.
    fn spin(&self) -> bool {
        (0..SPINS).any(|_| {
            core::hint::spin_loop();
            !self.inbound.is_empty()
        })
    }

    /// Sleep until a signal: for room for a record of `room` bytes, if any,
    /// and, if `receiving`, for a record. Returns at once if there is either
    /// already, and may return without either.
    fn sleep(&mut self, room: Option<usize>, receiving: bool) {
        let full = room.is_none_or(|len| self.outbound.prepare_to_wait(len));
        let empty = !receiving || self.inbound.prepare_to_wait();
        if full && empty {
            self.sleeps += 1;
            // A notification that can't be waited on will bring no news of
            // the other end either.
            let badges = notification::wait(self.notification).unwrap_or(signal::HANG_UP);
            self.hung_up |= badges & signal::HANG_UP != 0;
        }
        self.outbound.done_waiting();
        self.inbound.done_waiting();
    }
}
