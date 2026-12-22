//! Channels between a client and the server of an export, for clients that
//! want more than calls through the kernel (`sap-channel`, `sap-rpc`).
//!
//! The client asks for one with the capability it calls the server with
//! (`parent::OPEN_CHANNEL`), then calls the server, which sees a client it
//! has no channel for and asks for its own end (`parent::ACCEPT_CHANNEL`).
//!
//! The client pays for a channel, from its overhead (`crate::overhead`), but
//! only the supervisor can free it, once neither end uses it any more: were
//! it the client's to free, the client could take the pages from under the
//! server, and its end would. An end is done when its process says so
//! (`parent::CLOSE_CHANNEL`) or is gone; the other then hears of it, by the
//! signal `HANG_UP`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use sap_channel::{SLOT_BITS, signal};
use sap_process::{channel, parent, process_slot};
use sap_ring::Layout;
use sap_rt::abi::{object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::{account, notification, slots, untyped};

use crate::objects::{drop_slot, slot};
use crate::supervisor::{Answer, Supervisor};

/// How many channels there are at once, at most: as many as there are slots for.
const MAX_CHANNELS: usize = 64;

/// log2 of the memory of one: its pages, two CNodes and a notification.
pub const CHUNK_BITS: u8 = 16;

/// What the supervisor keeps of a channel, as places among `Channel::slots`:
/// the pages of the client's ring to the server, then of the server's to the
/// client; the client's notification; the CNodes that capabilities to the
/// client and to the server travel through; and the signals that tell each
/// that the other is gone.
const FRAMES: usize = 0;
const NOTIFICATION: usize = 2 * channel::RING_PAGES;
const TO_CLIENT: usize = NOTIFICATION + 1;
const TO_SERVER: usize = NOTIFICATION + 2;
const CLIENT_HANG_UP: usize = NOTIFICATION + 3;
const SERVER_HANG_UP: usize = NOTIFICATION + 4;
const SLOTS: usize = NOTIFICATION + 5;

/// The rights to a page of a ring that an end only reads, and that it writes.
const READ_ONLY: usize = rights::READ;
const READ_WRITE: usize = rights::READ | rights::WRITE;

/// One end of a channel, by the role of its process.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Client,
    Server,
}

/// A channel, until neither end uses it.
pub struct Channel {
    /// Its number, by which both ends name it.
    id: usize,
    /// The badge the client calls the server with.
    badge: usize,
    /// The names of the two components, and whether each may still use its
    /// end. The server's counts from the start: it is yet to accept it.
    client: String,
    client_open: bool,
    server: String,
    server_open: bool,
    accepted: bool,
    /// The server's notification, and the bit of it that says that the client
    /// is gone, different for each channel of a server.
    notification: usize,
    hang_up: usize,
    /// The number of the overhead that pays for it, its client's, and the
    /// memory it is made from, by its id and slot.
    pub payer: usize,
    chunk: (u64, usize),
    /// The first of its `SLOTS` slots.
    slots: usize,
}

impl Channel {
    /// The client doesn't use its end any more.
    fn close_client(&mut self) {
        if !self.client_open {
            return;
        }
        self.client_open = false;
        if self.accepted && self.server_open {
            let _ = notification::signal(self.slots + SERVER_HANG_UP);
        }
        // One it never accepted is none of its business.
        self.server_open &= self.accepted;
    }

    /// The server doesn't use its end any more, or never will.
    fn close_server(&mut self) {
        if !self.server_open {
            return;
        }
        self.server_open = false;
        if self.client_open {
            let _ = notification::signal(self.slots + CLIENT_HANG_UP);
        }
    }

    /// Put the capabilities to `side`'s end into the slots from `first`, in
    /// the order of `sap_process::channel`.
    fn copy_end(&self, side: Side, first: usize) -> Result<(), sap_rt::sys::Error> {
        let layout = Layout::new(0, channel::DATA_PAGES);
        let (sends, receives) = (FRAMES, FRAMES + channel::RING_PAGES);
        let (inbound, outbound) = match side {
            Side::Client => (receives, sends),
            Side::Server => (sends, receives),
        };
        for page in 0..channel::RING_PAGES {
            let (reader, writer) = match layout.producer_writes(page) {
                true => (READ_ONLY, READ_WRITE),
                false => (READ_WRITE, READ_ONLY),
            };
            slot(first + channel::INBOUND + page)
                .copy_from(slot(self.slots + inbound + page), reader)?;
            slot(first + channel::OUTBOUND + page)
                .copy_from(slot(self.slots + outbound + page), writer)?;
        }

        let clients = self.slots + NOTIFICATION;
        let (own, other, take_from, put_into) = match side {
            Side::Client => (clients, self.notification, TO_CLIENT, TO_SERVER),
            Side::Server => (self.notification, clients, TO_SERVER, TO_CLIENT),
        };
        slot(first + channel::NOTIFICATION).copy_from(slot(own), rights::READ)?;
        slot(first + channel::DOORBELL).mint_from(slot(other), rights::WRITE, signal::DOORBELL)?;
        slot(first + channel::TAKE_FROM).copy_from(slot(self.slots + take_from), rights::ALL)?;
        slot(first + channel::PUT_INTO).copy_from(slot(self.slots + put_into), rights::WRITE)
    }

    /// Give its slots back, and its memory to `account`, the overhead's.
    fn free(&self, account: usize) {
        // Its signals, unlike the rest, aren't all made from its memory.
        for at in self.slots..self.slots + SLOTS {
            let _ = slot(at).delete();
        }
        slots::free_range(self.slots, SLOTS);
        let (id, chunk) = self.chunk;
        let _ = account::release(account, id);
        drop_slot(chunk);
    }
}

/// Make a channel's objects from the untyped memory in slot `chunk`, into the
/// `SLOTS` slots from `first`, for a server that waits on `notification` and
/// tells its clients apart by `hang_up`.
fn make_objects(
    chunk: usize,
    first: usize,
    notification: usize,
    hang_up: usize,
) -> Result<(), sap_rt::sys::Error> {
    // Depth 0 names the CNode itself as the destination.
    let cnode = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    let make = |object_type, size_bits, place, count| {
        untyped::retype(chunk, object_type, size_bits, cnode, first + place, count)
    };
    make(object::FRAME_4K, 0, FRAMES, 2 * channel::RING_PAGES)?;
    make(object::CNODE, SLOT_BITS, TO_CLIENT, 2)?;
    make(object::NOTIFICATION, 0, NOTIFICATION, 1)?;

    let clients = slot(first + NOTIFICATION);
    slot(first + CLIENT_HANG_UP).mint_from(clients, rights::WRITE, signal::HANG_UP)?;
    slot(first + SERVER_HANG_UP).mint_from(slot(notification), rights::WRITE, hang_up)
}

/// What `OPEN_CHANNEL` and `ACCEPT_CHANNEL` answer if there is none to give.
fn refused() -> Answer {
    Answer::Reply(parent::NO_CHANNEL, vec![], vec![])
}

impl Supervisor {
    /// Answer instance `index`'s `parent::OPEN_CHANNEL`, which came with
    /// `caps` capabilities: a channel to the server that the first of them
    /// calls, if it was made for this instance and has none yet.
    pub fn open_channel(&mut self, index: usize, caps: usize) -> Answer {
        let asker = &self.instance(index).name;
        let mut clients = self.clients.iter();
        let client = clients.find(|client| {
            let export = self.exports[client.export].endpoint;
            caps == 1
                && client.component == *asker
                && slot(self.window).badge_on(export) == Ok(Some(client.badge))
        });
        let Some(client) = client else {
            return refused();
        };

        let export = &self.exports[client.export];
        let badge = client.badge;
        let has_one = self
            .channels
            .iter()
            .any(|channel| channel.badge == badge && channel.client_open);
        let is_full = self.channels.len() == MAX_CHANNELS;
        if export.component == *asker || has_one || is_full {
            return refused();
        }

        let (client, server) = (asker.clone(), export.component.clone());
        let Some(channel) = self.new_channel(badge, client, server, export.notification) else {
            return refused();
        };
        let id = channel.id;
        self.channels.push(channel);
        self.give_end(self.channels.len() - 1, Side::Client, vec![id])
    }

    /// A channel from component `client`, which calls with `badge`, to
    /// `server`, which waits on `notification`; none if the client has as many
    /// as it may, or memory or slots are missing.
    fn new_channel(
        &mut self,
        badge: usize,
        client: String,
        server: String,
        notification: usize,
    ) -> Option<Channel> {
        // Of the server's channels, those it may still hear about.
        let used = self
            .channels
            .iter()
            .fold(signal::DOORBELL, |used, channel| {
                let is_its = channel.server == server && channel.server_open;
                used | if is_its { channel.hang_up } else { 0 }
            });
        // None if the server's notification has no bit left.
        let hang_up = 1usize.checked_shl(used.trailing_ones())?;

        let overhead = self.overhead(&client).ok()?;
        let (payer, account) = (overhead.id, overhead.account);
        let first = slots::alloc_range(SLOTS)?;
        let Some(chunk) = slots::alloc() else {
            slots::free_range(first, SLOTS);
            return None;
        };
        let memory = account::allocate(account, CHUNK_BITS, process_slot::CNODE, chunk);
        let Ok(memory) = memory else {
            slots::free_range(first, SLOTS);
            slots::free(chunk);
            return None;
        };

        let channel = Channel {
            id: self.next_channel,
            badge,
            client,
            client_open: true,
            server,
            server_open: true,
            accepted: false,
            notification,
            hang_up,
            payer,
            chunk: (memory.id, chunk),
            slots: first,
        };
        if make_objects(chunk, first, notification, hang_up).is_err() {
            channel.free(account);
            return None;
        }
        self.next_channel += 1;
        Some(channel)
    }

    /// Answer instance `index`'s `parent::ACCEPT_CHANNEL`: its end of the
    /// channel that the client with `badge` opened to it.
    pub fn accept_channel(&mut self, index: usize, badge: usize) -> Answer {
        let asker = &self.instance(index).name;
        let opened = self.channels.iter().position(|channel| {
            channel.badge == badge
                && channel.server == *asker
                && channel.client_open
                && channel.server_open
                && !channel.accepted
        });
        let Some(opened) = opened else {
            return refused();
        };
        let channel = &mut self.channels[opened];
        channel.accepted = true;
        let words = vec![channel.id, channel.hang_up];
        self.give_end(opened, Side::Server, words)
    }

    /// The answer that gives `side` its end of channel `index`. If it can't be
    /// given, because whoever pays for the server took back the memory of its
    /// notification, that end is closed.
    fn give_end(&mut self, index: usize, side: Side, words: Vec<usize>) -> Answer {
        let outgoing = self.outgoing..self.outgoing + channel::CAPABILITIES;
        let channel = &mut self.channels[index];
        if channel.copy_end(side, outgoing.start).is_ok() {
            return Answer::Reply(0, words, outgoing.map(Give::moved).collect());
        }

        match side {
            Side::Client => channel.close_client(),
            Side::Server => channel.close_server(),
        }
        self.free_channels();
        for at in outgoing {
            let _ = slot(at).delete();
        }
        refused()
    }

    /// Instance `index` doesn't use its end of channel `id` any more
    /// (`parent::CLOSE_CHANNEL`).
    pub fn close_channel(&mut self, index: usize, id: usize) -> Answer {
        let asker = self.instance(index).name.clone();
        if let Some(channel) = self.channels.iter_mut().find(|channel| channel.id == id) {
            if channel.client == asker {
                channel.close_client();
            } else if channel.server == asker {
                channel.close_server();
            }
        }
        self.free_channels();
        Answer::Reply(0, vec![], vec![])
    }

    /// Component `name`'s process is gone, and with it its end of every
    /// channel. If it `restarts`, the next one may still accept those the
    /// last one hadn't.
    pub fn close_channels_of(&mut self, name: &str, restarts: bool) {
        for channel in &mut self.channels {
            if channel.client == name {
                channel.close_client();
            }
            if channel.server == name && (channel.accepted || !restarts) {
                channel.close_server();
            }
        }
        self.free_channels();
    }

    /// Free the channels neither end uses, and with the last one of a client
    /// that is gone, its overhead.
    fn free_channels(&mut self) {
        let overheads = &self.overheads;
        self.channels.retain(|channel| {
            let is_used = channel.client_open || channel.server_open;
            let payer = overheads.iter().find(|o| o.id == channel.payer);
            if !is_used && let Some(payer) = payer {
                channel.free(payer.account);
            }
            is_used
        });
        self.free_overheads();
    }
}
