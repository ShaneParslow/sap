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
//! - **With capabilities**, on a channel set up for them: up to
//!   `MAX_CAPABILITIES` go with a message, each moved or copied by the kernel
//!   (`capabilities`). One that couldn't be given, or was revoked on the way,
//!   is missing at the other end, and the message arrives all the same.
//!
//! What it doesn't promise: that a message sent was received (only an answer
//! says that), or that the other side is quick, or answers at all. An end that
//! won't wait forever sets a deadline (`Channel::set_deadline`).
//!
//! **Setting one up** is the work of whoever starts the two processes, and
//! is described by `End`. It also reports a death: a notification can't tell
//! that nobody is left to signal it, so whoever hears that a process ended
//! signals the other end's notification with the badge `signal::HANG_UP`.
//! The supervisor does both for its components (`sap_rt::channels`).
//!
//! **How a message travels.** One of up to half the ring is one record of the
//! ring. A longer one is cut into pieces, records in a row with its kind and
//! id, all but the last marked `MORE`: the receiver takes the first ones
//! while the sender writes the next. The last also says how many
//! capabilities the message brings.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod capabilities;
mod inbox;

use core::sync::atomic::{AtomicU32, Ordering};

use sap_ring::{Consumer, Layout, Producer, Space};
use sap_sys::timer::Alarm;
use sap_sys::{notification, sys};

pub use capabilities::{Capabilities, MAX_CAPABILITIES, Received, SLOT_BITS};
pub use sap_sys::endpoint::Give;

use capabilities::{Landing, Outbox};
use inbox::Inbox;

/// Badges to signal an end's notification with, each a bit.
pub mod signal {
    /// The other end's process, that there is something to look at.
    pub const DOORBELL: u64 = 1 << 0;
    /// Whoever set the channel up, that the other end's process is gone.
    pub const HANG_UP: u64 = 1 << 1;
    /// Something of this end's own process: a timer, that a deadline has passed, or a
    /// device that the process drives.
    pub const OWN: u64 = 1 << 2;
    /// The process's parent, that it is to finish: save what it wants to keep, and exit.
    pub const FINISH: u64 = 1 << 3;
    /// The process's parent, that a client opened a channel to it
    /// (`sap_process::parent::NEXT_CHANNEL`).
    pub const OPENED: u64 = 1 << 4;
}

/// The bit of a record's kind that says that more of the message follows.
pub const MORE: u32 = 1 << 31;

/// Where a record's kind says how many capabilities come with it.
pub const CAPABILITIES_SHIFT: u32 = 24;
const CAPABILITIES_MASK: u32 = 0x1f;
const _: () = assert!(MAX_CAPABILITIES <= CAPABILITIES_MASK as usize);

/// A message's kind is less than this.
pub const KINDS: u32 = 1 << CAPABILITIES_SHIFT;

/// What the kind of a channel's record holds.
#[derive(Clone, Copy)]
struct Header {
    /// The message's kind.
    kind: u32,
    /// How many capabilities come with it.
    capabilities: usize,
    /// Whether more of the message follows.
    more: bool,
}

impl Header {
    fn of(record_kind: u32) -> Self {
        // Bits that mean nothing stay in the kind, which is then too large.
        let known = MORE | CAPABILITIES_MASK << CAPABILITIES_SHIFT;
        Header {
            kind: record_kind & !known,
            capabilities: (record_kind >> CAPABILITIES_SHIFT & CAPABILITIES_MASK) as usize,
            more: record_kind & MORE != 0,
        }
    }
}

/// How many times a receiver looks for a message before it sleeps, on a machine with
/// several CPUs.
const SPINS: u32 = 64;

/// How many times this program's receivers do (`set_cpus`).
static SPINS_HERE: AtomicU32 = AtomicU32::new(SPINS);

/// Say that the machine has `cpus` CPUs. With one, the sender can't run while the receiver
/// looks for its message, so receivers sleep at once from now on.
pub fn set_cpus(cpus: usize) {
    let spins = if cpus == 1 { 0 } else { SPINS };
    SPINS_HERE.store(spins, Ordering::Relaxed);
}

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
    /// For a channel that carries capabilities.
    pub capabilities: Option<Capabilities>,
}

/// A message received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'a> {
    /// What the message is, as its sender says: never 0, and less than `KINDS`.
    pub kind: u32,
    /// Chosen by the sender, for example to match an answer to a request.
    pub id: u64,
    /// Its bytes, starting on a word boundary, as Cap'n Proto needs. `None` if
    /// it was longer than the channel's buffer: it was dropped.
    pub body: Option<&'a [u8]>,
    /// The capabilities that came with it.
    pub capabilities: Received,
}

/// Why a channel didn't do what it was asked. Unless a deadline is the reason, it
/// never does again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other end's process is gone.
    Closed,
    /// The other end broke the rules: it published something that isn't a
    /// record, or pieces that don't make a message.
    Corrupt,
    /// The deadline has passed (`Channel::set_deadline`). What was to be
    /// received may still arrive. What was to be sent wasn't, and if a part of
    /// it was, nothing can be sent any more: from then on the error is `Closed`.
    TimedOut,
    /// There is a deadline, but no timer that signals it (`Channel::timed`).
    NoTimer,
}

/// What to do once a channel isn't used any more, for whoever mapped it: call
/// `run` with `with`. Dropping this does it.
pub struct Release {
    pub run: fn([u64; 2]),
    pub with: [u64; 2],
}

impl Drop for Release {
    fn drop(&mut self) {
        (self.run)(self.with);
    }
}

/// One end of a channel.
pub struct Channel<'b> {
    outbound: Producer,
    inbound: Consumer,
    notification: usize,
    inbox: Inbox<'b>,
    outbox: Option<Outbox>,
    /// Whether a signal said that the other end's process is gone.
    hung_up: bool,
    /// Whether a message was sent in part and given up.
    broken_off: bool,
    /// Until when to wait, and what wakes this end then, with what to do once
    /// that isn't used any more.
    deadline: Option<u64>,
    alarm: Option<(Alarm, Release)>,
    /// How often this end slept, waiting for a message or for room.
    pub sleeps: usize,
    /// Last, so that it is dropped last: nothing uses the rings after it.
    release: Option<Release>,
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
            inbox: Inbox::new(buffer, end.capabilities.as_ref().map(Landing::new)),
            outbox: end.capabilities.as_ref().map(Outbox::new),
            hung_up: false,
            broken_off: false,
            deadline: None,
            alarm: None,
            sleeps: 0,
            release: None,
        }
    }

    /// With `release` to run when the channel is dropped, for example to unmap
    /// its rings.
    pub fn releasing(mut self, release: Release) -> Self {
        self.release = Some(release);
        self
    }

    /// With the timer at `timer`, which signals this end's notification with
    /// `signal::OWN`, for deadlines. `release` runs when the channel is dropped,
    /// for example to delete the timer.
    pub fn timed(mut self, timer: usize, release: Release) -> Self {
        self.alarm = Some((Alarm::new(timer), release));
        self
    }

    /// Give up waiting, with `Error::TimedOut`, once the time (`sys::time`) is
    /// `deadline`, in this and all later calls, until another is set; wait as
    /// long as it takes if there is none. A call that needn't wait doesn't look
    /// at the time.
    pub fn set_deadline(&mut self, deadline: Option<u64>) {
        self.deadline = deadline;
    }

    /// The deadline set.
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// End the channel, for the buffer it received into.
    pub fn into_buffer(self) -> &'b mut [u64] {
        self.inbox.into_buffer()
    }

    /// Send a message, waiting while the ring lacks room for it. `kind` is
    /// not 0, and less than `KINDS`.
    ///
    /// It doesn't receive while it waits. If both ends send this way at the
    /// same time, each more than the ring holds, both wait forever; an end
    /// that can't rule that out uses `send_receiving`.
    pub fn send(&mut self, kind: u32, id: u64, body: &[u8]) -> Result<(), Error> {
        self.send_pieces(kind, id, body, &[], None)
    }

    /// As `send`, with capabilities, at most `MAX_CAPABILITIES`, on a channel
    /// that carries them. Those moved are gone from here when it returns, if
    /// they could be given.
    pub fn send_with(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        gives: &[Give],
    ) -> Result<(), Error> {
        self.send_pieces(kind, id, body, gives, None)
    }

    /// Send a message, and hand each message that arrives while the ring
    /// lacks room for it to `arrived`, so two ends can send to each other at
    /// the same time. `gives` as for `send_with`.
    pub fn send_receiving(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        gives: &[Give],
        mut arrived: impl FnMut(Message),
    ) -> Result<(), Error> {
        self.send_pieces(kind, id, body, gives, Some(&mut arrived))
    }

    fn send_pieces(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        gives: &[Give],
        arrived: Option<&mut dyn FnMut(Message)>,
    ) -> Result<(), Error> {
        let mut has_begun = false;
        let sent = self.send_all(kind, id, body, gives, arrived, &mut has_begun);
        // The other end would take the next message for the rest of this one.
        self.broken_off |= sent.is_err() && has_begun;
        sent
    }

    /// Send a message, and say as soon as a part of it is in the ring, or with the
    /// kernel, that it `has_begun`.
    fn send_all(
        &mut self,
        kind: u32,
        id: u64,
        body: &[u8],
        gives: &[Give],
        mut arrived: Option<&mut dyn FnMut(Message)>,
        has_begun: &mut bool,
    ) -> Result<(), Error> {
        assert!(kind != 0 && kind < KINDS, "channel: a kind out of range");
        assert!(gives.len() <= MAX_CAPABILITIES, "channel: too many");
        assert!(
            gives.is_empty() || self.outbox.is_some(),
            "channel: it carries no capabilities"
        );
        self.inbox.check()?;
        if self.hung_up || self.broken_off {
            return Err(Error::Closed);
        }

        let longest = self.outbound.max_body();
        let mut rest = body;
        loop {
            let (piece, after) = rest.split_at(rest.len().min(longest));
            let is_last = after.is_empty();
            let flags = match is_last {
                true => (gives.len() as u32) << CAPABILITIES_SHIFT,
                false => MORE,
            };
            if is_last {
                self.put(gives, &mut arrived)?;
                *has_begun |= !gives.is_empty();
            }

            while !self.outbound.try_send(kind | flags, id, piece) {
                self.wait_for(Space::Record(piece.len()), &mut arrived)?;
            }
            *has_begun = true;

            if is_last {
                if let Some(outbox) = &mut self.outbox {
                    outbox.published(gives.len(), &self.outbound);
                }
                return Ok(());
            }
            rest = after;
        }
    }

    /// Put `gives` where the other end takes them from, waiting while their
    /// places are taken.
    fn put(
        &mut self,
        gives: &[Give],
        arrived: &mut Option<&mut dyn FnMut(Message)>,
    ) -> Result<(), Error> {
        let Some(outbox) = &self.outbox else {
            return Ok(());
        };
        if gives.is_empty() {
            return Ok(());
        }

        if let Some(space) = outbox.needs(gives.len()) {
            while !self.outbound.has(space) {
                self.wait_for(space, arrived)?;
            }
        }
        match &mut self.outbox {
            Some(outbox) => outbox.put(gives).map_err(|_| self.inbox.fail()),
            None => Ok(()),
        }
    }

    /// Wait until there may be `space`, or, with `arrived`, until something
    /// arrived, and take that in.
    fn wait_for(
        &mut self,
        space: Space,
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
        self.sleep(Some(space), arrived.is_some())
    }

    /// Whether a message of `len` bytes, with any capabilities, can be sent
    /// without waiting. Never, if it is longer than half the ring.
    pub fn has_room(&self, len: usize) -> bool {
        if len > self.outbound.max_body() || !self.outbound.has(Space::Record(len)) {
            return false;
        }
        let outbox = self.outbox.as_ref();
        let slots = outbox.and_then(|outbox| outbox.needs(MAX_CAPABILITIES));
        slots.is_none_or(|space| self.outbound.has(space))
    }

    /// For an end that waits for several channels at once, with a wait of its
    /// own: say that it is about to sleep until there is a message here and
    /// room to send one of `len` bytes, so that the other end signals. False
    /// if there are both already, or the other end is gone: don't sleep.
    /// Either way, call `woke` afterwards, and `hang_up` if a signal said so.
    pub fn prepare_to_sleep(&mut self, len: usize) -> bool {
        if self.hung_up {
            return false;
        }
        // Room only grows until this end sends, so if there is enough, no
        // signal is needed when there is more.
        if !self.has_room(len) {
            self.outbound.prepare_to_wait(Space::Record(len));
        }
        let empty = self.inbound.prepare_to_wait();
        empty || !self.has_room(len)
    }

    /// The same for an end that takes messages whether or not it has room to send: it
    /// sleeps until there is a message, or room to send one of `wanted` bytes, if it wants
    /// to.
    pub fn prepare_to_receive(&mut self, wanted: Option<usize>) -> bool {
        if self.hung_up {
            return false;
        }
        if let Some(len) = wanted
            && !self.has_room(len)
        {
            self.outbound.prepare_to_wait(Space::Record(len));
        }
        let empty = self.inbound.prepare_to_wait();
        empty && !wanted.is_some_and(|len| self.has_room(len))
    }

    /// Say that this end is awake.
    pub fn woke(&mut self) {
        self.outbound.done_waiting();
        self.inbound.done_waiting();
    }

    /// The other end's process is gone: what it sent whole still arrives.
    pub fn hang_up(&mut self) {
        self.hung_up = true;
    }

    /// Whether the other end's process is gone, as far as this end heard.
    pub fn is_hung_up(&self) -> bool {
        self.hung_up
    }

    /// How many messages the ring can hold at once, at most.
    pub fn max_messages(&self) -> usize {
        self.inbound.max_records()
    }

    /// Delete what is left of the last message's capabilities now, not when the next one
    /// arrives. Whoever gave them may be waiting for them not to be in use any more.
    pub fn delete_capabilities(&mut self) {
        self.inbox.delete_capabilities();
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
                self.sleep(None, true)?;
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
    /// without copying it, if it came in one piece and brought no
    /// capabilities.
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
            let is_plain = next.is_none_or(|record| record.kind < KINDS);
            if !is_plain || !self.inbox.is_empty() || (next.is_none() && self.hung_up) {
                return self.receive().map(read);
            }
            if next.is_some() {
                break;
            }
            self.sleep(None, true)?;
        }

        // SAFETY: the caller's guarantee.
        let result = unsafe {
            self.inbound.try_recv_in_place(|record, body| {
                read(Message {
                    kind: record.kind,
                    id: record.id,
                    body: Some(body),
                    capabilities: Received::default(),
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
        (0..SPINS_HERE.load(Ordering::Relaxed)).any(|_| {
            core::hint::spin_loop();
            !self.inbound.is_empty()
        })
    }

    /// Sleep until a signal: for `space`, if any, and, if `receiving`, for a
    /// record. Returns at once if there is either already, and may return
    /// without either; fails if the deadline has passed.
    fn sleep(&mut self, space: Option<Space>, receiving: bool) -> Result<(), Error> {
        if let Some(deadline) = self.deadline {
            if sys::time() >= deadline {
                return Err(Error::TimedOut);
            }
            let (alarm, _) = self.alarm.as_mut().ok_or(Error::NoTimer)?;
            alarm.signal_by(deadline).map_err(|_| Error::NoTimer)?;
        }

        let full = space.is_none_or(|space| self.outbound.prepare_to_wait(space));
        let empty = !receiving || self.inbound.prepare_to_wait();
        if full && empty {
            self.sleeps += 1;
            // A notification that can't be waited on will bring no news of
            // the other end either.
            let badges = notification::wait(self.notification).unwrap_or(signal::HANG_UP);
            self.hung_up |= badges & signal::HANG_UP != 0;
        }
        self.woke();
        Ok(())
    }
}
