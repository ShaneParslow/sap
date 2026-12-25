//! A server's ends of the channels that its clients open, for a
//! `sap_rpc::Listener`: each end is taken from the server's parent when that signals, or
//! the client's first call arrives, mapped, and given back once the client is gone.
//!
//! There may be as many as the server's notification has signals for, about sixty.
//! Most of what one takes the client pays for, the memory that its calls are received
//! into as well (`sap_process::channel::BUFFER`). The server has a few slots and an
//! entry for each. If it lacks memory for those, the client gets no channel, and
//! calls through the kernel instead.

use alloc::boxed::Box;
use alloc::vec::Vec;

use sap_channel::{Channel, End, MAX_CAPABILITIES, signal};
use sap_process::channel::{BUFFER_PAGES, CAPABILITIES, NOTIFICATION};
use sap_process::{parent, process_slot};
use sap_rpc::{Channels, ClientChannel, Entry, Objects};
use sap_sys::abi::{attr, rights};
use sap_sys::endpoint;
use sap_sys::{sys, tcb, vspace};

use super::{Error, PAGE, RINGS_SIZE, TABLE_SPAN, Tables, call, map_rings};
use crate::slots::{self, OwnedSlot, slot};
use crate::timers::Timer;

/// The longest call a server receives on a channel, in words, with all that a call
/// has around its params.
pub const MAX_CALL: usize = BUFFER_PAGES * PAGE / size_of::<u64>();

/// The addresses of one channel: its rings, then what its calls are received into.
const PLACE_SIZE: usize = RINGS_SIZE + BUFFER_PAGES * PAGE;

/// What the slots of one channel are for, by the place of the first: the capabilities
/// of the end, the pages its calls are received into, the capabilities that land with
/// messages, and those to objects that the client uses by number.
const BUFFER: usize = CAPABILITIES;
const LANDING: usize = BUFFER + BUFFER_PAGES;
const ADOPTED: usize = LANDING + MAX_CAPABILITIES;

/// Where a server's ends of channels come from.
pub trait Ends {
    /// The badge of a client whose channel was neither taken nor given back yet.
    fn next(&mut self) -> Option<u64>;

    /// Put the end of the channel that the client with `badge` opened into the empty
    /// slots from `first`: its `CAPABILITIES`, then its `BUFFER_PAGES` frames. None if
    /// there is no such channel.
    fn take(&mut self, badge: u64, first: usize) -> Option<Taken>;

    /// The end of channel `id` isn't used any more, or won't be.
    fn give_back(&mut self, id: u64);
}

/// A server's end of a channel.
#[derive(Clone, Copy)]
pub struct Taken {
    /// The channel's number.
    pub id: u64,
    /// The bit of the server's notification that says that the client is gone.
    pub hang_up: u64,
}

/// The program's parent, which makes the channels to the exports of its own
/// (`sap_process::parent`).
pub struct Parent;

impl Ends for Parent {
    fn next(&mut self) -> Option<u64> {
        let ([badge, _], _) = call(parent::NEXT_CHANNEL, &[], &[], 0, 0).ok()?;
        Some(badge)
    }

    fn take(&mut self, badge: u64, first: usize) -> Option<Taken> {
        let accept = parent::ACCEPT_CHANNEL;
        let ([id, hang_up], caps) = call(accept, &[badge], &[], first, CAPABILITIES).ok()?;

        let buffer = first + BUFFER;
        let pages = call(parent::TAKE_BUFFER, &[id], &[], buffer, BUFFER_PAGES);
        let pages = pages.map_or(0, |(_, pages)| pages);
        if caps != CAPABILITIES || pages != BUFFER_PAGES {
            self.give_back(id);
            return None;
        }
        Some(Taken { id, hang_up })
    }

    fn give_back(&mut self, id: u64) {
        let close = parent::CLOSE_CHANNEL;
        let _ = endpoint::call(process_slot::PARENT, close, &[id], &[], &mut []);
    }
}

/// What a channel in use has besides its `ClientChannel`: its number, and the first
/// of its slots.
#[derive(Clone, Copy)]
struct Place {
    id: u64,
    first: usize,
}

/// The channels of a server's clients.
///
/// They all signal one notification, which this binds to the thread that listens, or asks
/// for a timer before that.
pub struct Acceptor<E = Parent> {
    ends: E,
    /// Where the channels are mapped, `PLACE_SIZE` for each, and the page tables of
    /// what was in use so far.
    address: usize,
    tables: Vec<Tables>,
    /// How many objects each client may use by number.
    objects: usize,
    /// By place, and none in those not in use.
    clients: Vec<Option<ClientChannel<'static>>>,
    places: Vec<Option<Place>>,
    is_bound: bool,
}

impl Acceptor {
    /// Channels from the program's parent, mapped from `address` on, on each of which
    /// the client may use `objects` objects by number, `sap_rpc::MAX_OBJECTS` at
    /// most. The gigabyte around `address` must be used for nothing else.
    pub fn new(address: usize, objects: usize) -> Self {
        Acceptor::with(Parent, address, objects, false)
    }

    /// A timer that the thread hears of while it waits for calls
    /// (`sap_rpc::Serve`).
    pub fn timer(&mut self) -> Result<Timer, Error> {
        let notification = self.bind_own()?;
        Timer::new(notification.number(), signal::OWN).map_err(Error::Timer)
    }

    /// Have the thread hear from the program's parent while it waits for calls, also
    /// before there is a channel (`sap_rpc::Serve::finish`).
    pub fn hear_parent(&mut self) -> Result<(), Error> {
        self.bind_own().map(drop)
    }

    /// Bind the program's notification to the thread: a capability to it.
    fn bind_own(&mut self) -> Result<OwnedSlot, Error> {
        let notification = OwnedSlot::empty().ok_or(Error::NoSlot)?;
        crate::parent::notification(notification.number())?;
        self.bind(notification.number())?;
        Ok(notification)
    }
}

impl<E: Ends> Acceptor<E> {
    /// The same with channels from `ends`. `is_bound` says whether the notification
    /// they signal is bound to the thread already.
    pub fn with(ends: E, address: usize, objects: usize, is_bound: bool) -> Self {
        assert!(address.is_multiple_of(TABLE_SPAN), "channels: an address");
        Acceptor {
            ends,
            address,
            tables: Vec::new(),
            objects,
            clients: Vec::new(),
            places: Vec::new(),
            is_bound,
        }
    }

    /// Have the thread hear of `notification`, the one for all channels, while it
    /// waits for calls.
    fn bind(&mut self, notification: usize) -> Result<(), Error> {
        if !self.is_bound {
            tcb::bind_notification(process_slot::TCB, notification)?;
            self.is_bound = true;
        }
        Ok(())
    }

    /// A place that isn't in use, with page tables for its addresses. None if there
    /// is no memory for another one.
    fn free_place(&mut self) -> Option<usize> {
        let free = self.places.iter().position(Option::is_none);
        let place = free.unwrap_or(self.places.len());
        if free.is_none() {
            self.places.try_reserve(1).ok()?;
            self.clients.try_reserve(1).ok()?;
        }

        while self.tables.len() * TABLE_SPAN < (place + 1) * PLACE_SIZE {
            self.tables.try_reserve(1).ok()?;
            let first = slots::alloc_range(Tables::SLOTS)?;
            let address = self.address + self.tables.len() * TABLE_SPAN;
            match Tables::new(first, address) {
                Ok(tables) => self.tables.push(tables),
                Err(_) => {
                    slots::free_range(first, Tables::SLOTS);
                    return None;
                }
            }
        }

        if free.is_none() {
            self.places.push(None);
            self.clients.push(None);
        }
        Some(place)
    }

    /// The channel of the client with `badge`, in place `place`, using the empty
    /// slots from `first`.
    fn take(
        &mut self,
        badge: u64,
        place: usize,
        first: usize,
    ) -> Option<(Taken, ClientChannel<'static>)> {
        let mut entries: Vec<Option<Entry>> = Vec::new();
        entries.try_reserve_exact(self.objects).ok()?;
        entries.resize(self.objects, None);

        let taken = self.ends.take(badge, first)?;
        let base = self.address + place * PLACE_SIZE;
        let bound = self.bind(first + NOTIFICATION);
        let end = bound.and_then(|()| Ok(map_end(first, base)?));
        let Ok(end) = end else {
            self.ends.give_back(taken.id);
            return None;
        };

        // SAFETY: `map_end` mapped these pages for this alone, zeroed or written by
        // whoever had them before; they stay until `ended`, which drops the channel
        // first.
        let buffer = unsafe {
            let words = sap_sys::address::mapped::<u64>(base + RINGS_SIZE);
            core::slice::from_raw_parts_mut(words, MAX_CALL)
        };
        // SAFETY: it mapped the rings, too, for this end alone.
        let channel = unsafe { Channel::new(end, buffer) };
        // Taken back in `ended`.
        let entries = Box::leak(entries.into_boxed_slice());
        let client = ClientChannel {
            badge,
            channel,
            object: None,
            objects: Objects::new(entries, process_slot::CNODE, first + ADOPTED),
            hang_up: taken.hang_up,
        };
        Some((taken, client))
    }

    /// Give back the slots of a place, and with the capabilities in them all that was
    /// mapped.
    fn free_slots(&self, first: usize) {
        for at in first..first + LANDING {
            let _ = slot(at).delete();
        }
        slots::free_range(first, ADOPTED + self.objects);
    }
}

/// Map the end of a channel whose capabilities are in the slots from `first`, and what
/// its calls are received into, from address `base` on.
fn map_end(first: usize, base: usize) -> Result<End, sys::Error> {
    for page in 0..BUFFER_PAGES {
        vspace::map_frame(
            first + BUFFER + page,
            process_slot::VSPACE,
            base + RINGS_SIZE + page * PAGE,
            rights::READ | rights::WRITE,
            attr::EXECUTE_NEVER,
        )?;
    }
    map_rings(first, base, first + LANDING)
}

impl<E: Ends> Channels<'static> for Acceptor<E> {
    fn start(&mut self) {
        // Without it, the server still hears of a channel when its client calls.
        if !self.is_bound
            && let Some(notification) = OwnedSlot::empty()
            && crate::parent::notification(notification.number()).is_ok()
        {
            let _ = self.bind(notification.number());
        }
        self.accept_opened();
    }

    fn accept_opened(&mut self) {
        while let Some(badge) = self.ends.next() {
            if !self.accept(badge) {
                self.ends.give_back(badge - parent::CONNECTION_BADGES);
            }
        }
    }

    fn clients(&mut self) -> &mut [Option<ClientChannel<'static>>] {
        &mut self.clients
    }

    fn accept(&mut self, badge: u64) -> bool {
        let Some(place) = self.free_place() else {
            return false;
        };
        let Some(first) = slots::alloc_range(ADOPTED + self.objects) else {
            return false;
        };
        let Some((Taken { id, .. }, client)) = self.take(badge, place, first) else {
            self.free_slots(first);
            return false;
        };
        self.places[place] = Some(Place { id, first });
        self.clients[place] = Some(client);
        true
    }

    fn ended(&mut self, place: usize, mut client: ClientChannel<'static>) {
        client.objects.clear();
        let entries = client.objects.into_entries();
        // SAFETY: `take` leaked it from a box, and nothing else has it.
        drop(unsafe { Box::from_raw(entries) });
        drop(client.channel);

        if let Some(Place { id, first }) = self.places[place].take() {
            self.free_slots(first);
            self.ends.give_back(id);
        }
    }
}
