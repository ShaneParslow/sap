//! Channels between a client and the server of an export, for clients that
//! want more than calls through the kernel (`sap-channel`, `sap-rpc`).
//!
//! The client asks for one with any capability it has to call the server
//! (`parent::OPEN_CHANNEL`). Whose endpoint that is to says which server it is;
//! its badge may be the server's own, and is none of the supervisor's business.
//! So the client gets another capability, to call the server with on this
//! channel, with a badge that no other has. It takes its end
//! (`parent::TAKE_END`). The server hears of the channel by a signal
//! (`signal::OPENED`), or by a call with that capability, and asks for its own end by that
//! badge (`parent::NEXT_CHANNEL`, `parent::ACCEPT_CHANNEL`).
//!
//! A channel gives its client no more than it had. The new capability is to
//! nothing but the connection (`parent::CONNECTION_BADGES`), only servers that
//! say they know this get to see such a badge (`Component.takesChannels`), and a
//! client whose own capability can't pass others gets no channel, which could.
//!
//! The client pays for a channel, from its overhead (`crate::overhead`), but
//! only the supervisor can free it, once neither end uses it any more: were
//! it the client's to free, the client could take the pages from under the
//! server, and its end would. An end is done when its process says so
//! (`parent::CLOSE_CHANNEL`) or is gone; the other then hears of it, by a signal.
//!
//! The client's end waits on a notification of the channel's, or on the component's own,
//! which its threads may wait on for everything (`parent::ON_NOTIFICATION`). A server's
//! always does the latter. On one that is shared, each channel has another signal to say
//! that the other end is gone.
//!
//! The supervisor is a server, too, of its own interfaces, and takes channels to itself
//! (`OwnEnds`): a component's description may be longer than a call through the kernel.
//!
//! TODO: when a supervisor runs under another, pass on to that one what is to a
//! server it doesn't know; it has to be settled first who pays, how many each
//! may have, and what ends them with the supervisor that asked.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use sap_channel::{SLOT_BITS, signal};
use sap_process::{channel, parent};
use sap_ring::Layout;
use sap_rt::abi::{object, rights};
use sap_rt::channels::{Ends, Taken};
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::{account, notification, slots, untyped};

use crate::instance::Instance;
use crate::objects::{drop_slot, make_room, new_badged, slot};
use crate::serve::Reply;
use crate::supervisor::{
    API_BADGE, BADGE_INDEX, CLIENT_RIGHTS, COMPOSED_BADGE, COMPOSITIONS_BADGE, HANDLE_BADGE,
    StartError, Supervisor,
};

/// log2 of the memory of one: its pages, two CNodes, a notification, and as much as the
/// supervisor writes down about it (`RECORD`).
pub const CHUNK_BITS: u8 = 16;

/// How many bytes the supervisor writes down about a channel, at most: its entry,
/// with two names of up to a thousand bytes, and its slots.
const RECORD: usize = 4000;

/// log2 of the memory for the supervisor's own end of one: more than the entry and slots
/// that `sap_rt::channels::Acceptor` has for it.
pub const RECORDS_BITS: u8 = 12;

/// The memory for the objects of one is what is left.
const _: () = {
    const CNODE: usize = 64 << SLOT_BITS;
    const NOTIFICATION: usize = 64;
    let objects = PAGES * 4096 + 2 * CNODE + NOTIFICATION;
    assert!(objects + RECORD <= 1 << CHUNK_BITS);
};

/// What the supervisor keeps of a channel, as places among `Channel::slots`:
/// the pages of the client's ring to the server, then of the server's to the
/// client, then what the server receives into; the client's notification; the
/// CNodes that capabilities to the client and to the server travel through; and
/// the signals that tell each that the other is gone.
const FRAMES: usize = 0;
const BUFFER: usize = 2 * channel::RING_PAGES;
const PAGES: usize = BUFFER + channel::BUFFER_PAGES;
const NOTIFICATION: usize = PAGES;
const TO_CLIENT: usize = NOTIFICATION + 1;
const TO_SERVER: usize = NOTIFICATION + 2;
const CLIENT_HANG_UP: usize = NOTIFICATION + 3;
const SERVER_HANG_UP: usize = NOTIFICATION + 4;
const SLOTS: usize = NOTIFICATION + 5;

/// The rights to a page of a ring that an end only reads, and to what it writes or
/// signals too.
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
    /// Its number, by which both ends name it, never used again.
    id: u64,
    /// The names of the two components, the server's none if that is the supervisor
    /// itself, and whether each may still use its end. The server's counts from the
    /// start: it is yet to accept it.
    client: String,
    client_open: bool,
    /// If the client is still being loaded, by this load: the loader uses the end, to read
    /// the client's image.
    load: Option<u64>,
    server: Option<String>,
    server_open: bool,
    accepted: bool,
    /// The server's notification, and the bit of it that says that the client is gone.
    notification: usize,
    hang_up: u64,
    /// The same for the client, if its end waits on the component's.
    client_waits: Option<(usize, u64)>,
    /// The number of the overhead that pays for it, its client's, and the
    /// memory it is made from.
    pub payer: usize,
    chunk: Chunk,
    /// Set aside, and not used, for what the supervisor writes down about its own end,
    /// if one is.
    records: Option<Chunk>,
    /// The first of its `SLOTS` slots.
    slots: usize,
}

impl Channel {
    /// The badge the client calls the server with on this channel.
    fn badge(&self) -> u64 {
        parent::CONNECTION_BADGES + self.id
    }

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

    /// The signals it has of `notification`, one of a component's.
    fn signals_of(&self, notification: usize) -> u64 {
        let is_servers = self.server_open && self.notification == notification;
        let clients = self.client_waits.filter(|_| self.client_open);
        let is_clients = clients.filter(|(own, _)| *own == notification);
        (if is_servers { self.hang_up } else { 0 }) | is_clients.map_or(0, |(_, hang_up)| hang_up)
    }

    /// The client is to let go of its end, as its process, or what that was to be, is
    /// gone.
    fn hang_up_client(&self) {
        let _ = notification::signal(self.slots + CLIENT_HANG_UP);
    }

    /// The server doesn't use its end any more, or never will.
    fn close_server(&mut self) {
        if !self.server_open {
            return;
        }
        self.server_open = false;
        if self.client_open {
            self.hang_up_client();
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
        // An end may signal itself, for example by a timer.
        slot(first + channel::NOTIFICATION).copy_from(slot(own), READ_WRITE)?;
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
        self.chunk.release(account);
        if let Some(records) = &self.records {
            records.release(account);
        }
    }
}

/// Memory of an account, by its id there and its slot.
struct Chunk {
    id: u64,
    slot: usize,
}

impl Chunk {
    /// 2^`bits` bytes of `account`.
    fn new(account: usize, bits: u8) -> Option<Self> {
        let at = slots::alloc()?;
        match account::allocate(account, bits, slot(at)) {
            Ok(memory) => Some(Chunk {
                id: memory.id,
                slot: at,
            }),
            Err(_) => {
                slots::free(at);
                None
            }
        }
    }

    /// Give it back to `account`, which it is of.
    fn release(&self, account: usize) {
        let _ = account::release(account, self.id);
        drop_slot(self.slot);
    }
}

/// Who serves what a capability calls.
struct Called {
    /// The component's name; none for the supervisor itself.
    server: Option<String>,
    /// Its endpoint, and the notification it waits on.
    endpoint: usize,
    notification: usize,
}

/// The supervisor's own ends of channels, for its `Acceptor`.
pub struct OwnEnds(pub Rc<RefCell<Supervisor>>);

impl Ends for OwnEnds {
    fn next(&mut self) -> Option<u64> {
        self.0.borrow().next_channel_to(None)
    }

    fn take(&mut self, badge: u64, first: usize) -> Option<Taken> {
        self.0.borrow_mut().take_own_end(badge, first)
    }

    fn give_back(&mut self, id: u64) {
        self.0.borrow_mut().close_own_end(id);
    }
}

/// Make a channel's objects from the untyped memory in slot `chunk`, into the
/// `SLOTS` slots from `first`, for a server that waits on `notification` and
/// tells its clients apart by `hang_up`. `client_waits` is the same for the client, if its
/// end waits on the component's notification.
fn make_objects(
    chunk: usize,
    first: usize,
    notification: usize,
    hang_up: u64,
    client_waits: Option<(usize, u64)>,
) -> Result<(), sap_rt::sys::Error> {
    let make = |object_type, size_bits, place, count| {
        untyped::retype(chunk, object_type, size_bits, slot(first + place), count)
    };
    make(object::FRAME_4K, 0, FRAMES, PAGES)?;
    make(object::CNODE, SLOT_BITS, TO_CLIENT, 2)?;

    let clients = slot(first + NOTIFICATION);
    let client_hang_up = match client_waits {
        Some((own, hang_up)) => {
            clients.copy_from(slot(own), READ_WRITE)?;
            hang_up
        }
        None => {
            make(object::NOTIFICATION, 0, NOTIFICATION, 1)?;
            signal::HANG_UP
        }
    };
    slot(first + CLIENT_HANG_UP).mint_from(clients, rights::WRITE, client_hang_up)?;
    slot(first + SERVER_HANG_UP).mint_from(slot(notification), rights::WRITE, hang_up)
}

/// Tell a server that waits on `notification` that there is a channel for it.
fn signal_opened(notification: usize) -> Result<(), StartError> {
    let signal = new_badged(notification, rights::WRITE, signal::OPENED)?;
    let signalled = notification::signal(signal);
    drop_slot(signal);
    signalled.map_err(|_| StartError::OverLimit)
}

/// What `OPEN_CHANNEL` and `ACCEPT_CHANNEL` answer if there is none to give.
fn refused() -> Reply {
    Reply::label(parent::NO_CHANNEL)
}

impl Supervisor {
    /// Answer instance `index`'s `parent::OPEN_CHANNEL`, which came with
    /// `caps` capabilities: a channel to the server that the first of them
    /// calls, if it takes any and has none with this client yet. `waits_on` says which
    /// notification the client's end is to wait on.
    pub fn open_channel(&mut self, index: usize, waits_on: u64, caps: usize) -> Reply {
        let Instance { name, load, .. } = self.instance(index);
        let (asker, load) = (name.clone(), *load);
        if caps != 1 || make_room(RECORD + (1 << RECORDS_BITS)).is_err() {
            return refused();
        }
        let Some(called) = self.server_called(slot(self.window)) else {
            return refused();
        };
        let mut channels = self.channels.iter();
        let has_one = channels.any(|channel| {
            let is_askers = channel.client == asker && channel.load == load;
            channel.client_open && is_askers && channel.server == called.server
        });
        if called.server.as_ref() == Some(&asker) || has_one {
            return refused();
        }

        let own = match waits_on {
            parent::ON_NOTIFICATION => match self.notification_of(index) {
                Ok(own) => Some(own),
                Err(_) => return refused(),
            },
            _ => None,
        };

        let (endpoint, notification) = (called.endpoint, called.notification);
        let Some(channel) = self.new_channel(asker, load, called, own) else {
            return refused();
        };
        let (id, badge) = (channel.id, channel.badge());
        let hang_up = channel
            .client_waits
            .map_or(signal::HANG_UP, |(_, hang_up)| hang_up);
        self.channels.push(channel);
        match new_badged(endpoint, CLIENT_RIGHTS, badge) {
            Ok(server) => {
                // If it can't, the server hears of the channel by a call.
                let _ = signal_opened(notification);
                Reply {
                    words: vec![id, hang_up],
                    gives: vec![Give::moved(server)],
                    ..Reply::label(0)
                }
            }
            Err(_) => {
                self.close_channel(index, id);
                refused()
            }
        }
    }

    /// The server that the capability in `asked` calls, if it takes channels and
    /// the capability may do all that one allows.
    fn server_called(&self, asked: SlotRef) -> Option<Called> {
        // The badge that it calls `endpoint` with, if it does.
        let badge_on = |endpoint| {
            let sender = asked.sender_on(endpoint).ok().flatten()?;
            let is_full = sender.rights & CLIENT_RIGHTS == CLIENT_RIGHTS;
            is_full.then_some(sender.badge)
        };

        if let Some(badge) = badge_on(self.endpoint) {
            let is_object = matches!(
                badge & !BADGE_INDEX,
                API_BADGE | HANDLE_BADGE | COMPOSED_BADGE | COMPOSITIONS_BADGE
            );
            return is_object.then_some(Called {
                server: None,
                endpoint: self.endpoint,
                notification: self.notification,
            });
        }
        let mut servers = self.servers.iter().flatten();
        let server =
            servers.find(|server| server.takes_channels && badge_on(server.endpoint).is_some())?;
        Some(Called {
            server: Some(server.component.clone()),
            endpoint: server.endpoint,
            notification: server.notification,
        })
    }

    /// Answer instance `index`'s `parent::TAKE_END`: its end of channel `id`,
    /// which it opened.
    pub fn take_end(&mut self, index: usize, id: u64) -> Reply {
        let asker = &self.instance(index).name;
        let mut channels = self.channels.iter();
        let opened = channels.position(|channel| {
            channel.id == id && channel.client_open && channel.client == *asker
        });
        match opened {
            Some(opened) => self.give_end(opened, Side::Client, vec![id]),
            None => refused(),
        }
    }

    /// A signal of `notification`, one of a component's, that means nothing else: none if
    /// there is none left.
    fn unused_signal(&self, notification: usize) -> Option<u64> {
        let others = signal::DOORBELL | signal::OWN | signal::FINISH | signal::OPENED;
        let channels = self.channels.iter();
        let used = channels.fold(others, |used, channel| {
            used | channel.signals_of(notification)
        });
        1u64.checked_shl(used.trailing_ones())
    }

    /// A channel from component `client`, or from the loader for its `load`, to the server
    /// `called`; none if the client has as many as it may, or memory or slots are missing.
    /// The client's end waits on `own`, the component's notification, if that is given.
    fn new_channel(
        &mut self,
        client: String,
        load: Option<u64>,
        called: Called,
        own: Option<usize>,
    ) -> Option<Channel> {
        let Called {
            server,
            notification,
            ..
        } = called;
        let hang_up = self.unused_signal(notification)?;
        let client_waits = match own {
            Some(own) => Some((own, self.unused_signal(own)?)),
            None => None,
        };

        let overhead = self.overhead(&client).ok()?;
        let (payer, account) = (overhead.id, overhead.account);
        let first = slots::alloc_range(SLOTS)?;
        let Some(chunk) = Chunk::new(account, CHUNK_BITS) else {
            slots::free_range(first, SLOTS);
            return None;
        };

        let mut channel = Channel {
            id: self.next_channel,
            client,
            client_open: true,
            load,
            server,
            server_open: true,
            accepted: false,
            notification,
            hang_up,
            client_waits,
            payer,
            chunk,
            records: None,
            slots: first,
        };
        let is_own = channel.server.is_none();
        if is_own {
            channel.records = Chunk::new(account, RECORDS_BITS);
        }
        let made = make_objects(
            channel.chunk.slot,
            first,
            notification,
            hang_up,
            client_waits,
        );
        if made.is_err() || (is_own && channel.records.is_none()) {
            channel.free(account);
            return None;
        }
        self.next_channel += 1;
        Some(channel)
    }

    /// Answer instance `index`'s `parent::NEXT_CHANNEL`: the badge of a client whose
    /// channel to it waits for it.
    pub fn next_channel(&self, index: usize) -> Reply {
        match self.next_channel_to(Some(&self.instance(index).name)) {
            Some(badge) => Reply {
                words: vec![badge],
                ..Reply::label(0)
            },
            None => refused(),
        }
    }

    /// The badge of the client of the first channel to `server` that waits for it.
    fn next_channel_to(&self, server: Option<&str>) -> Option<u64> {
        let mut channels = self.channels.iter();
        let waiting = channels.find(|channel| {
            let is_open = channel.client_open && channel.server_open;
            channel.server.as_deref() == server && is_open && !channel.accepted
        });
        waiting.map(Channel::badge)
    }

    /// Answer instance `index`'s `parent::ACCEPT_CHANNEL`: its end of the
    /// channel that the client with `badge` opened to it.
    pub fn accept_channel(&mut self, index: usize, badge: u64) -> Reply {
        let asker = Some(self.instance(index).name.clone());
        let Some(opened) = self.accepted(asker, badge) else {
            return refused();
        };
        let channel = &self.channels[opened];
        let words = vec![channel.id, channel.hang_up];
        self.give_end(opened, Side::Server, words)
    }

    /// The channel, by its place, that the client with `badge` opened to `server`, which
    /// accepts it now.
    fn accepted(&mut self, server: Option<String>, badge: u64) -> Option<usize> {
        let mut channels = self.channels.iter();
        let opened = channels.position(|channel| {
            channel.badge() == badge
                && channel.server == server
                && channel.client_open
                && channel.server_open
                && !channel.accepted
        })?;
        self.channels[opened].accepted = true;
        Some(opened)
    }

    /// Put the supervisor's own end of the channel that the client with `badge` opened to
    /// it, with what it receives into, into the empty slots from `first`
    /// (`Ends::take`).
    fn take_own_end(&mut self, badge: u64, first: usize) -> Option<Taken> {
        let opened = self.accepted(None, badge)?;
        let channel = &self.channels[opened];
        let taken = Taken {
            id: channel.id,
            hang_up: channel.hang_up,
        };

        let buffer = first + channel::CAPABILITIES;
        let copied = channel.copy_end(Side::Server, first).and_then(|()| {
            (0..channel::BUFFER_PAGES).try_for_each(|page| {
                let frame = slot(channel.slots + BUFFER + page);
                slot(buffer + page).copy_from(frame, READ_WRITE)
            })
        });
        if copied.is_err() {
            self.close_own_end(taken.id);
            return None;
        }
        Some(taken)
    }

    /// The supervisor doesn't use its own end of channel `id` any more.
    fn close_own_end(&mut self, id: u64) {
        let mut channels = self.channels.iter_mut();
        let is_it = |channel: &&mut Channel| channel.id == id && channel.server.is_none();
        if let Some(channel) = channels.find(is_it) {
            channel.close_server();
        }
        self.free_channels();
    }

    /// Answer instance `index`'s `parent::TAKE_BUFFER`: what it receives into on channel
    /// `id`, which it accepted.
    pub fn take_buffer(&mut self, index: usize, id: u64) -> Reply {
        let asker = &self.instance(index).name;
        let mut channels = self.channels.iter();
        let accepted = channels.find(|channel| {
            let is_its = channel.server.as_ref() == Some(asker);
            channel.id == id && is_its && channel.accepted && channel.server_open
        });
        let Some(channel) = accepted else {
            return refused();
        };

        let frames = channel.slots + BUFFER;
        let frames = frames..frames + channel::BUFFER_PAGES;
        Reply {
            gives: frames.map(Give::copy).collect(),
            ..Reply::label(0)
        }
    }

    /// The answer that gives `side` its end of channel `index`. If it can't be
    /// given, because whoever pays for the server took back the memory of its
    /// notification, that end is closed.
    fn give_end(&mut self, index: usize, side: Side, words: Vec<u64>) -> Reply {
        let outgoing = self.outgoing..self.outgoing + channel::CAPABILITIES;
        let channel = &mut self.channels[index];
        if channel.copy_end(side, outgoing.start).is_ok() {
            return Reply {
                label: 0,
                words,
                gives: outgoing.map(Give::moved).collect(),
            };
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
    pub fn close_channel(&mut self, index: usize, id: u64) -> Reply {
        let asker = self.instance(index).name.clone();
        if let Some(channel) = self.channels.iter_mut().find(|channel| channel.id == id) {
            if channel.client == asker {
                channel.close_client();
            } else if channel.server.as_ref() == Some(&asker) {
                channel.close_server();
            }
        }
        self.free_channels();
        Reply::label(0)
    }

    /// Component `name`'s process is gone, and with it its end of every channel. If it
    /// was still being loaded, the loader has the end, and hears that it is to let go. If
    /// the component `restarts`, the next process may still accept the channels that the
    /// last one hadn't.
    pub fn close_channels_of(&mut self, name: &str, restarts: bool) {
        for channel in &mut self.channels {
            if channel.client == name {
                match channel.load {
                    Some(_) => channel.hang_up_client(),
                    None => channel.close_client(),
                }
            }
            let is_server = channel.server.as_deref() == Some(name);
            if is_server && (channel.accepted || !restarts) {
                channel.close_server();
            }
        }
        self.free_channels();
    }

    /// The loader is done with load `number`, and uses the end of its channel no more.
    pub fn close_channels_for(&mut self, number: u64) {
        for channel in &mut self.channels {
            if channel.load == Some(number) {
                channel.close_client();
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
