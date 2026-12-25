//! Channels to the servers a program calls, and to its own clients, made by
//! the program's parent (`sap_process::parent::OPEN_CHANNEL`): the client
//! opens one with any capability it has to call the server (`Room::open`),
//! and the server accepts it (`Acceptor`, for a `sap_rpc::Listener`, which needs a
//! heap). Each gets its end's capabilities and maps the rings; when a channel is
//! dropped, its place is empty again and the parent hears of it.
//!
//! A channel starts as a connection to nothing: the client says which objects
//! it has capabilities to (`sap_rpc::Connection::adopt`), the one it opened the
//! channel with included.

#[cfg(feature = "heap")]
mod acceptor;
#[cfg(feature = "heap")]
mod to_server;

#[cfg(feature = "heap")]
pub use acceptor::{Acceptor, Ends, MAX_CALL, Taken};
#[cfg(feature = "heap")]
pub use to_server::ToServer;

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, Release, signal};
use sap_process::channel::{
    CAPABILITIES, DATA_PAGES, DOORBELL, INBOUND, NOTIFICATION, OUTBOUND, PUT_INTO, RING_PAGES,
    TAKE_FROM,
};
use sap_process::{parent, process_slot};
use sap_ring::Layout;
use sap_rpc::{Connection, Object, Stash, Window, label};
use sap_sys::abi::{attr, error, object, rights};
use sap_sys::endpoint::{self, Give};
use sap_sys::{sys, untyped, vspace};

use crate::account;
use crate::slots::slot;
use crate::timers::{self, Timer};

const PAGE: usize = 4096;

/// The addresses of a channel's rings.
const RINGS_SIZE: usize = 2 * RING_PAGES * PAGE;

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

/// A page table of the lowest level maps this much.
const TABLE_SPAN: usize = 2 << 20;

/// Why there is no channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The parent won't make one: the capability isn't to a server it knows and
    /// that takes channels, or can't pass capabilities, or there is a channel to
    /// that server already, or too many. Or the server has no place for it.
    /// Calls through the kernel still work.
    Refused,
    /// The room's memory couldn't be had.
    Account(account::Error),
    /// Nor a slot, or a timer.
    NoSlot,
    Timer(timers::Error),
    Kernel(sys::Error),
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// The page tables for `TABLE_SPAN` bytes of addresses, until dropped.
struct Tables {
    /// The first of its slots: the memory of the tables, then the tables.
    slots: usize,
    /// That memory, in the program's account.
    memory: u64,
}

impl Tables {
    /// How many tables there are at most, one for each level but the first, and log2
    /// of the memory for as many.
    const MOST: usize = 4;
    const BITS: u8 = 14;
    /// How many slots they take.
    const SLOTS: usize = 1 + Self::MOST;

    /// Those that are missing for the addresses from `address` on, using the
    /// `Tables::SLOTS` empty slots from `slots`.
    fn new(slots: usize, address: usize) -> Result<Self, Error> {
        let chunk = account::allocate(process_slot::ACCOUNT, Self::BITS, slot(slots));
        let tables = Tables {
            slots,
            memory: chunk.map_err(Error::Account)?.id,
        };
        tables.map(address)?;
        Ok(tables)
    }

    fn map(&self, address: usize) -> Result<(), sys::Error> {
        for table in self.slots + 1..self.slots + Self::SLOTS {
            untyped::retype(self.slots, object::PAGE_TABLE, 0, slot(table), 1)?;
            match vspace::map_page_table(table, process_slot::VSPACE, address) {
                Ok(()) => {}
                // Every level is there.
                Err(e) if e.0 == error::DELETE_FIRST => return slot(table).delete(),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Drop for Tables {
    fn drop(&mut self) {
        let _ = account::release(process_slot::ACCOUNT, self.memory);
        for table in self.slots..self.slots + Self::SLOTS {
            let _ = slot(table).delete();
        }
    }
}

/// Room for a client's ends of channels: slots, and addresses with the page tables for
/// them. No channel may be in it any more when it is dropped.
pub struct Room {
    /// The first of its slots.
    slots: usize,
    address: usize,
    places: usize,
    _tables: Tables,
}

/// A channel to a server, and the capability to call the server with on it,
/// which goes with the channel, as the one to its own parent does.
pub struct Opened<'r> {
    pub channel: Channel<'r>,
    pub server: usize,
    /// The notification that the channel's end waits on.
    notification: usize,
}

impl<'r> Opened<'r> {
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
        Tables::SLOTS + places * PLACE_SLOTS
    }

    /// Room for `places` channels at `address`, using the `Room::slots` empty
    /// slots from `slots`, and 16 KiB of the program's account for page
    /// tables. The gigabyte around `address` must be the room's alone: its
    /// page tables go with it.
    pub fn new(slots: usize, address: usize, places: usize) -> Result<Self, Error> {
        assert!(
            address.is_multiple_of(TABLE_SPAN) && places * RINGS_SIZE <= TABLE_SPAN,
            "channels: a room is the start of 2 MiB"
        );
        Ok(Room {
            slots,
            address,
            places,
            _tables: Tables::new(slots, address)?,
        })
    }

    /// The first slot of place `place`.
    fn place(&self, place: usize) -> usize {
        assert!(place < self.places, "channels: no such place");
        self.slots + Tables::SLOTS + place * PLACE_SLOTS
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
        let taken = endpoint::call(opened.server, label::IN_RING, &[], &[], &mut [])?;
        match taken.info.label() {
            label::IN_RING => Ok(opened),
            _ => Err(Error::Refused),
        }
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
        let first = self.place(place);
        let (on_channel, own_parent) = (first + SERVER, first + PARENT);
        slot(own_parent).copy_from(slot(asker), rights::ALL)?;
        let gives = [Give::copy(server)];
        let asked = call_at(own_parent, parent::OPEN_CHANNEL, &[], &gives, on_channel, 1);
        let ([id, _], caps) = asked.inspect_err(|_| {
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
        let base = self.address + place * RINGS_SIZE;
        let end = map_rings(first, base, first + CAPABILITIES)?;
        // SAFETY: `map_rings` mapped both rings for this end alone, until `release`
        // is dropped, which the channel does last.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);
        Ok(Opened {
            channel,
            server: on_channel,
            notification: end.notification,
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

/// Call the parent about channels, with `label`, `words` and `gives`: the words
/// of its answer, and how many capabilities came with it, of at most `count`
/// into the slots from `first`.
pub(crate) fn call(
    label: usize,
    words: &[u64],
    gives: &[Give],
    first: usize,
    count: usize,
) -> Result<([u64; 2], usize), Error> {
    call_at(process_slot::PARENT, label, words, gives, first, count)
}

/// The same for the parent that the capability in slot `parent` calls.
fn call_at(
    parent: usize,
    label: usize,
    words: &[u64],
    gives: &[Give],
    first: usize,
    count: usize,
) -> Result<([u64; 2], usize), Error> {
    // The thread's own receive window is put back afterwards.
    let (programs, programs_count) = endpoint::receive_window();
    endpoint::set_receive_window(slot(first), count);
    let mut out = [0; 2];
    let reply = endpoint::call(parent, label, words, gives, &mut out);
    endpoint::set_receive_window(programs, programs_count);

    let info = reply?.info;
    if info.label() != 0 {
        return Err(Error::Refused);
    }
    Ok((out, info.extra_caps()))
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
