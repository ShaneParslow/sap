//! Channels to the servers a program calls, and to its own clients, made by
//! the program's parent (`sap_process::parent::OPEN_CHANNEL`): the client
//! opens one with any capability it has to call the server (`Room::open`),
//! and the server accepts it (`Acceptor`, for a `sap_rpc::Listener`). Each
//! gets its end's capabilities and maps the rings; when a channel is dropped,
//! its place is empty again and the parent hears of it.
//!
//! A channel starts as a connection to nothing: the client says which objects
//! it has capabilities to (`sap_rpc::Connection::adopt`), the one it opened the
//! channel with included.

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, Release, signal};
use sap_process::channel::{
    CAPABILITIES, DATA_PAGES, DOORBELL, INBOUND, NOTIFICATION, OUTBOUND, PUT_INTO, RING_PAGES,
    TAKE_FROM,
};
use sap_process::{parent, process_slot};
use sap_ring::Layout;
use sap_rpc::{Channels, ClientChannel, Connection, Entry, Object, Objects, Stash, Window, label};
use sap_sys::abi::{attr, error, object, rights};
use sap_sys::endpoint::{self, Give};
use sap_sys::{sys, tcb, untyped, vspace};

use crate::account;
use crate::slots::{OwnedSlot, slot};
use crate::timers::{self, Timer};

const PAGE: usize = 4096;

/// The addresses one channel takes, and its slots: its capabilities, then
/// those that land with messages, and a client's capability to call the server
/// with.
const PLACE_SIZE: usize = 2 * RING_PAGES * PAGE;
const SERVER: usize = CAPABILITIES + MAX_CAPABILITIES;
const PLACE_SLOTS: usize = SERVER + 1;

/// Slots for the memory of a room's page tables and the tables themselves,
/// and log2 of that memory, which is as much as they take.
const TABLES: usize = 4;
const TABLES_BITS: u8 = 14;
const TABLE_SLOTS: usize = 1 + TABLES;

/// The longest answer a server can give on a channel, in words: it is sent only
/// when there is room for all of it.
/// TODO: longer ones in parts, as calls are, once values of the store or files
/// need them; and mapped pages for those that are longer still.
pub const MAX_ANSWER: usize = Layout::new(0, DATA_PAGES).max_body() / size_of::<u64>();

/// The page tables of a room's lowest level map this much.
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

/// Room for a program's ends of channels: slots, and addresses with the page
/// tables for them.
pub struct Room {
    /// The first of its slots.
    slots: usize,
    address: usize,
    places: usize,
    /// The memory of its page tables, in the program's account.
    tables: u64,
}

/// A channel to a server, and the capability to call the server with on it,
/// which goes with the channel.
pub struct Opened<'r> {
    pub channel: Channel<'r>,
    pub server: usize,
    /// The notification that the channel's end waits on.
    notification: usize,
}

impl<'r> Opened<'r> {
    /// With a timer, for deadlines (`Channel::set_deadline`).
    pub fn timed(self) -> Result<Self, timers::Error> {
        let timer = Timer::new(self.notification, signal::TIMER)?;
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
        TABLE_SLOTS + places * PLACE_SLOTS
    }

    /// Room for `places` channels at `address`, using the `Room::slots` empty
    /// slots from `slots`, and 16 KiB of the program's account for page
    /// tables. The gigabyte around `address` must be the room's alone: its
    /// page tables go with it.
    pub fn new(slots: usize, address: usize, places: usize) -> Result<Self, Error> {
        assert!(
            address.is_multiple_of(TABLE_SPAN) && places * PLACE_SIZE <= TABLE_SPAN,
            "channels: a room is the start of 2 MiB"
        );
        let chunk = account::allocate(process_slot::ACCOUNT, TABLES_BITS, slot(slots))
            .map_err(Error::Account)?;
        let room = Room {
            slots,
            address,
            places,
            tables: chunk.id,
        };
        room.map_tables()?;
        Ok(room)
    }

    fn map_tables(&self) -> Result<(), sys::Error> {
        for table in self.slots + 1..self.slots + TABLE_SLOTS {
            untyped::retype(self.slots, object::PAGE_TABLE, 0, slot(table), 1)?;
            match vspace::map_page_table(table, process_slot::VSPACE, self.address) {
                Ok(()) => {}
                // Every level is there.
                Err(e) if e.0 == error::DELETE_FIRST => return slot(table).delete(),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The first slot of place `place`.
    fn place(&self, place: usize) -> usize {
        assert!(place < self.places, "channels: no such place");
        self.slots + TABLE_SLOTS + place * PLACE_SLOTS
    }

    /// A channel in place `place` to the server that `server` calls, any
    /// capability to it, receiving into `buffer`. Waits for the server to take
    /// it, as a call does.
    pub fn open<'r>(
        &'r self,
        place: usize,
        server: usize,
        buffer: &'r mut [u64],
    ) -> Result<Opened<'r>, Error> {
        let first = self.place(place);
        let on_channel = first + SERVER;
        let gives = [Give::copy(server)];
        let ([id, _], caps) = call(parent::OPEN_CHANNEL, &[], &gives, on_channel, 1)?;
        let release = Release {
            run: close,
            with: [id, first],
        };
        if caps != 1 {
            return Err(Error::Refused);
        }
        let ([..], caps) = call(parent::TAKE_END, &[id], &[], first, CAPABILITIES)?;
        if caps != CAPABILITIES {
            return Err(Error::Refused);
        }
        let end = self.map(place)?;
        // SAFETY: `map` mapped both rings for this end alone, until `release`
        // is dropped, which the channel does last.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);

        let taken = endpoint::call(on_channel, label::IN_RING, &[], &[], &mut [])?;
        match taken.info.label() {
            label::IN_RING => Ok(Opened {
                channel,
                server: on_channel,
                notification: end.notification,
            }),
            _ => Err(Error::Refused),
        }
    }

    /// The end of the channel that a client opened, which calls with `badge`, in
    /// place `place`. Also what to do when it isn't used any more, and the bit
    /// that says that the client is gone.
    fn accept(&self, place: usize, badge: usize) -> Result<(End, Release, usize), Error> {
        let first = self.place(place);
        let accept = parent::ACCEPT_CHANNEL;
        let ([id, hang_up], caps) = call(accept, &[badge], &[], first, CAPABILITIES)?;
        let release = Release {
            run: close,
            with: [id, first],
        };
        if caps != CAPABILITIES {
            return Err(Error::Refused);
        }
        Ok((self.map(place)?, release, hang_up))
    }

    /// Map the end of a channel whose capabilities are in the slots of place
    /// `place`, there.
    fn map(&self, place: usize) -> Result<End, sys::Error> {
        let first = self.place(place);
        let base = self.address + place * PLACE_SIZE;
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
                landing: first + CAPABILITIES,
            }),
        })
    }
}

impl Drop for Room {
    /// Give its memory back; no channel is in it any more.
    fn drop(&mut self) {
        let _ = account::release(process_slot::ACCOUNT, self.tables);
        for table in self.slots..self.slots + TABLE_SLOTS {
            let _ = slot(table).delete();
        }
    }
}

/// Call the parent about channels, with `label`, `words` and `gives`: the words
/// of its answer, and how many capabilities came with it, of at most `count`
/// into the slots from `first`.
fn call(
    label: usize,
    words: &[usize],
    gives: &[Give],
    first: usize,
    count: usize,
) -> Result<([usize; 2], usize), Error> {
    // The thread's own receive window is put back afterwards.
    let (programs, programs_count) = endpoint::receive_window();
    endpoint::set_receive_window(slot(first), count);
    let mut out = [0; 2];
    let reply = endpoint::call(process_slot::PARENT, label, words, gives, &mut out);
    endpoint::set_receive_window(programs, programs_count);

    let info = reply?.info;
    if info.label() != 0 {
        return Err(Error::Refused);
    }
    Ok((out, info.extra_caps()))
}

/// End the use of channel `id`, whose capabilities are in the slots from
/// `first`: without them nothing of it is mapped. Then tell the parent.
fn close([id, first]: [usize; 2]) {
    for at in (first..first + CAPABILITIES).chain([first + SERVER]) {
        let _ = slot(at).delete();
    }
    let _ = endpoint::call(
        process_slot::PARENT,
        parent::CLOSE_CHANNEL,
        &[id],
        &[],
        &mut [],
    );
}

/// What the server's end of one channel needs.
pub struct Place<'r> {
    /// What it receives into: the client's longest call is as long.
    pub buffer: &'r mut [u64],
    /// The objects the client may use on the channel.
    pub objects: Objects<'r>,
}

impl<'r> Place<'r> {
    /// How many slots `Place::each` needs for `places` places with `objects`
    /// objects each.
    pub const fn slots(places: usize, objects: usize) -> usize {
        places * objects
    }

    /// A place with each of `buffers` and `entries`, using the `Place::slots`
    /// empty slots from `slots`.
    pub fn each<const N: usize, const WORDS: usize, const OBJECTS: usize>(
        buffers: &'r mut [[u64; WORDS]; N],
        entries: &'r mut [[Option<Entry>; OBJECTS]; N],
        slots: usize,
    ) -> [Self; N] {
        let mut first = slots;
        let mut entries = entries.iter_mut();
        buffers.each_mut().map(|buffer| {
            let entries = entries.next().expect("as many as buffers");
            let objects = Objects::new(entries, process_slot::CNODE, first);
            first += OBJECTS;
            Place { buffer, objects }
        })
    }
}

/// The channels of a server's clients, for `Listener::run`: up to `N` at once,
/// in the places of a room. The clients of a server with no place left call
/// it through the kernel.
///
/// The parent gives a server one notification for all of them, which this
/// binds to the thread that accepts the first one, or asks for a timer.
pub struct Acceptor<'r, const N: usize> {
    room: &'r Room,
    /// What each place's channel uses, while there is none.
    places: [Option<Place<'r>>; N],
    /// What tells the channel in each place apart: `ClientChannel::hang_up`.
    hang_ups: [usize; N],
    is_bound: bool,
}

impl<'r, const N: usize> Acceptor<'r, N> {
    /// In the first `N` places of `room`, with what is in `places`.
    pub fn new(room: &'r Room, places: [Place<'r>; N]) -> Self {
        assert!(N <= room.places);
        Acceptor {
            room,
            places: places.map(Some),
            hang_ups: [0; N],
            is_bound: false,
        }
    }

    /// A timer that the thread hears of while it waits for calls
    /// (`sap_rpc::Serve`).
    pub fn timer(&mut self) -> Result<Timer, Error> {
        let notification = OwnedSlot::empty().ok_or(Error::NoSlot)?;
        let (_, caps) = call(parent::NOTIFICATION, &[], &[], notification.number(), 1)?;
        if caps != 1 {
            return Err(Error::Refused);
        }
        self.bind(notification.number())?;
        Timer::new(notification.number(), signal::TIMER).map_err(Error::Timer)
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

    /// The parent's end of the channel that the client with `badge` opened,
    /// in place `place`.
    fn ask(&mut self, place: usize, badge: usize) -> Result<(End, Release, usize), Error> {
        let asked = self.room.accept(place, badge)?;
        self.bind(asked.0.notification)?;
        Ok(asked)
    }
}

impl<'r, const N: usize> Channels<'r> for Acceptor<'r, N> {
    fn accept(&mut self, badge: usize) -> Option<ClientChannel<'r>> {
        let place = self.places.iter().position(Option::is_some)?;
        let (end, release, hang_up) = self.ask(place, badge).ok()?;
        let Place { buffer, objects } = self.places[place].take()?;
        self.hang_ups[place] = hang_up;
        // SAFETY: as in `Room::open`.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);
        Some(ClientChannel {
            badge,
            channel,
            object: None,
            objects,
            hang_up,
        })
    }

    fn ended(&mut self, mut client: ClientChannel<'r>) {
        client.objects.clear();
        let mut hang_ups = self.hang_ups.iter();
        let place = hang_ups.position(|&hang_up| hang_up == client.hang_up);
        let buffer = client.channel.into_buffer();
        if let Some(place) = place {
            self.hang_ups[place] = 0;
            self.places[place] = Some(Place {
                buffer,
                objects: client.objects,
            });
        }
    }
}
