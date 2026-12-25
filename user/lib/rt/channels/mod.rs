//! Channels to the servers a program calls, and to its own clients, made by
//! the program's parent (`sap_process::parent::OPEN_CHANNEL`): the client
//! opens one with any capability it has to call the server (`Room::open`, or
//! `Room::open_asker` for a thread that listens to other things too),
//! and the server accepts it (`Acceptor`, for a `sap_rpc::Listener`). Each gets
//! its end's capabilities and maps the rings; when a channel is dropped, its place
//! is empty again and the parent hears of it.
//!
//! A channel starts as a connection to nothing: the client says which objects
//! it has capabilities to (`sap_rpc::Connection::adopt`), the one it opened the
//! channel with included.

mod acceptor;
mod to_server;

pub use acceptor::{Acceptor, Ends, MAX_CALL, Taken};
pub use to_server::ToServer;

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, Release, signal};
use sap_process::channel::{
    CAPABILITIES, DATA_PAGES, DOORBELL, INBOUND, NOTIFICATION, OUTBOUND, PUT_INTO, RING_PAGES,
    TAKE_FROM,
};
use sap_process::{parent, process_slot};
use sap_ring::Layout;
use sap_rpc::{Asker, Connection, Object, Stash, Window, label};
use sap_sys::abi::{attr, rights};
use sap_sys::endpoint::{self, Give};
use sap_sys::{sys, vspace};

use crate::addresses::Addresses;
use crate::parent::{Error as ParentError, call_at};
use crate::slots::slot;
use crate::timers::{self, Timer};

const PAGE: usize = 4096;

/// The addresses of a channel's rings, in pages.
const RINGS_PAGES: usize = 2 * RING_PAGES;

/// The slots of a client's end: its capabilities, then those that land with messages,
/// and the capability to call the server with.
const SERVER: usize = CAPABILITIES + MAX_CAPABILITIES;
/// And the one to the parent that made it.
const PARENT: usize = SERVER + 1;
const PLACE_SLOTS: usize = PARENT + 1;

/// The longest answer a server can give on a channel, in words: it is sent only
/// when there is room for all of it.
/// TODO: longer ones in parts, as calls are, once values of the store or files
/// need them; and mapped pages for those that are longer still.
pub const MAX_ANSWER: usize = Layout::new(0, DATA_PAGES).max_body() / size_of::<u64>();

/// Why there is no channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The parent won't make one: the capability isn't to a server it knows and
    /// that takes channels, or can't pass capabilities, or there is a channel to
    /// that server already, or too many. Or the server has no place for it.
    /// Calls through the kernel still work.
    Refused,
    /// There is no slot for it, or no timer.
    NoSlot,
    Timer(timers::Error),
    Kernel(sys::Error),
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

impl From<ParentError> for Error {
    fn from(error: ParentError) -> Self {
        match error {
            ParentError::Refused => Error::Refused,
            ParentError::Kernel(error) => Error::Kernel(error),
        }
    }
}

/// Room for a client's ends of channels: slots and addresses. No channel may be in it
/// any more when it is dropped.
pub struct Room {
    /// The first of its slots.
    slots: usize,
    addresses: Addresses,
    places: usize,
}

/// A channel to a server, and the capability to call the server with on it,
/// which goes with the channel, as the one to its own parent does.
pub struct Opened<'r> {
    pub channel: Channel<'r>,
    pub server: usize,
    /// The notification that the channel's end waits on, and its signal that says that the
    /// server is gone.
    notification: usize,
    hang_up: u64,
}

impl<'r> Opened<'r> {
    /// Itself once the server has taken the channel, which this waits for.
    fn taken(self) -> Result<Self, Error> {
        let taken = endpoint::call(self.server, label::IN_RING, &[], &[], &mut [])?;
        match taken.info.label() {
            label::IN_RING => Ok(self),
            _ => Err(Error::Refused),
        }
    }

    /// With a timer, for deadlines (`Channel::set_deadline`).
    pub fn timed(self) -> Result<Self, timers::Error> {
        let timer = Timer::new(self.notification, signal::OWN)?;
        Ok(Opened {
            channel: timer.time(self.channel),
            ..self
        })
    }

    /// A connection over it, whose answers' capabilities arrive in `window`.
    pub fn connect(self, window: Window, stash: Stash<'r>) -> Connection<'r> {
        let server = Object {
            capability: self.server,
            window,
        };
        Connection::new(self.channel, server, stash)
    }
}

impl Room {
    /// How many slots a room for `places` channels takes.
    pub const fn slots(places: usize) -> usize {
        places * PLACE_SLOTS
    }

    /// Room for `places` channels, using the `Room::slots` empty slots from `slots`.
    pub fn new(slots: usize, places: usize) -> Result<Self, Error> {
        Ok(Room {
            slots,
            addresses: Addresses::new(places * RINGS_PAGES)?,
            places,
        })
    }

    /// The first slot of place `place`.
    fn place(&self, place: usize) -> usize {
        assert!(place < self.places, "channels: no such place");
        self.slots + place * PLACE_SLOTS
    }

    /// A channel in place `place` to the server that `server` calls, any
    /// capability to it, receiving into `buffer`. Waits for the server to take
    /// it, as a call does, so it is known to have.
    pub fn open<'r>(
        &'r self,
        place: usize,
        server: usize,
        buffer: &'r mut [u64],
    ) -> Result<Opened<'r>, Error> {
        let opened = self.open_for(process_slot::PARENT, place, server, buffer)?;
        opened.taken()
    }

    /// The same for a thread that waits on the program's notification for everything, as a
    /// server's does (`Acceptor::hear_parent`). The capabilities in answers arrive in
    /// `window`.
    pub fn open_asker<'r>(
        &'r self,
        place: usize,
        server: usize,
        window: Window,
        buffer: &'r mut [u64],
    ) -> Result<Asker<'r>, Error> {
        let own = parent::ON_NOTIFICATION;
        let opened = self.open_on(process_slot::PARENT, own, place, server, buffer)?;
        let opened = opened.taken()?;
        let server = Object {
            capability: opened.server,
            window,
        };
        Ok(Asker::new(opened.channel, server, opened.hang_up))
    }

    /// The same without waiting for the server, which may never take it. If it can't, or
    /// ends, the channel is closed.
    ///
    /// It is opened for the process whose parent capability is in slot `asker`, and that
    /// one pays for it: this program's own, or one that this program makes and that
    /// doesn't run yet.
    pub fn open_for<'r>(
        &'r self,
        asker: usize,
        place: usize,
        server: usize,
        buffer: &'r mut [u64],
    ) -> Result<Opened<'r>, Error> {
        self.open_on(asker, 0, place, server, buffer)
    }

    /// The same with an end that waits on what `waits_on` says (`parent::OPEN_CHANNEL`).
    fn open_on<'r>(
        &'r self,
        asker: usize,
        waits_on: u64,
        place: usize,
        server: usize,
        buffer: &'r mut [u64],
    ) -> Result<Opened<'r>, Error> {
        let first = self.place(place);
        let (on_channel, own_parent) = (first + SERVER, first + PARENT);
        slot(own_parent).copy_from(slot(asker), rights::ALL)?;
        let gives = [Give::copy(server)];
        let open = parent::OPEN_CHANNEL;
        let asked = call_at(own_parent, open, &[waits_on], &gives, on_channel, 1);
        let ([id, hang_up], caps) = asked.inspect_err(|_| {
            let _ = slot(own_parent).delete();
        })?;
        let release = Release {
            run: close,
            with: [id, first as u64],
        };
        if caps != 1 {
            return Err(Error::Refused);
        }
        let take = parent::TAKE_END;
        let taken = call_at(own_parent, take, &[id], &[], first, CAPABILITIES);
        let ([..], caps) = taken?;
        if caps != CAPABILITIES {
            return Err(Error::Refused);
        }
        let base = self.addresses.page(place * RINGS_PAGES);
        let end = map_rings(first, base, first + CAPABILITIES)?;
        // SAFETY: `map_rings` mapped both rings for this end alone, until `release`
        // is dropped, which the channel does last.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);
        Ok(Opened {
            channel,
            server: on_channel,
            notification: end.notification,
            hang_up,
        })
    }
}

/// Map the rings of the end of a channel whose capabilities are in the slots from
/// `first`, from address `base` on. Capabilities that come with messages land in the
/// slots from `landing`.
fn map_rings(first: usize, base: usize, landing: usize) -> Result<End, sys::Error> {
    let inbound = Layout::new(base, DATA_PAGES);
    let outbound = Layout::new(base + RING_PAGES * PAGE, DATA_PAGES);
    for (ring, frames, produces) in [(inbound, INBOUND, false), (outbound, OUTBOUND, true)] {
        for page in 0..RING_PAGES {
            let granted = match ring.producer_writes(page) == produces {
                true => rights::READ | rights::WRITE,
                false => rights::READ,
            };
            vspace::map_frame(
                first + frames + page,
                process_slot::VSPACE,
                ring.base + page * PAGE,
                granted,
                attr::EXECUTE_NEVER,
            )?;
        }
    }

    Ok(End {
        inbound,
        outbound,
        doorbell: first + DOORBELL,
        notification: first + NOTIFICATION,
        capabilities: Some(Capabilities {
            space: process_slot::CNODE,
            inbound: first + TAKE_FROM,
            outbound: first + PUT_INTO,
            landing,
        }),
    })
}

/// End the use of channel `id`, whose capabilities are in the slots from
/// `first`: without them nothing of it is mapped. Then tell the parent.
fn close([id, first]: [u64; 2]) {
    let first = first as usize;
    for at in (first..first + CAPABILITIES).chain([first + SERVER]) {
        let _ = slot(at).delete();
    }
    let own_parent = first + PARENT;
    let _ = endpoint::call(own_parent, parent::CLOSE_CHANNEL, &[id], &[], &mut []);
    let _ = slot(own_parent).delete();
}
