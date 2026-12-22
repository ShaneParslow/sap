//! Channels to the servers a program calls, and to its own clients, made by
//! the program's parent (`sap_process::parent::OPEN_CHANNEL`): the client
//! opens one with the capability it calls the server with (`Room::open`),
//! and the server accepts it (`Acceptor`, for a `sap_rpc::Listener`). Each
//! gets its end's capabilities and maps the rings; when a channel is dropped,
//! its place is empty again and the parent hears of it.

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, Release};
use sap_process::channel::{
    CAPABILITIES, DATA_PAGES, DOORBELL, INBOUND, NOTIFICATION, OUTBOUND, PUT_INTO, RING_PAGES,
    TAKE_FROM,
};
use sap_process::{parent, process_slot};
use sap_ring::Layout;
use sap_rpc::{Channels, ClientChannel, label};
use sap_sys::abi::{attr, error, object, rights};
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint::{self, Give};
use sap_sys::sys::ipc_buffer;
use sap_sys::{sys, tcb, untyped, vspace};

use crate::account;

const PAGE: usize = 4096;

/// The addresses one channel takes, and its slots: its capabilities, then
/// those that land with messages.
const PLACE_SIZE: usize = 2 * RING_PAGES * PAGE;
const PLACE_SLOTS: usize = CAPABILITIES + MAX_CAPABILITIES;

/// Slots for the memory of a room's page tables and the tables themselves,
/// and log2 of that memory, which is as much as they take.
const TABLES: usize = 4;
const TABLES_BITS: u8 = 14;
const TABLE_SLOTS: usize = 1 + TABLES;

/// The page tables of a room's lowest level map this much.
const TABLE_SPAN: usize = 2 << 20;

/// Why there is no channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The parent won't make one: the capability isn't one it made for this
    /// program to call a server with, or there is one already, or too many.
    /// Or the server takes none. Calls through the kernel still work.
    Refused,
    /// The room's memory couldn't be had.
    Account(account::Error),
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
        let chunk = account::allocate(
            process_slot::ACCOUNT,
            TABLES_BITS,
            process_slot::CNODE,
            slots,
        )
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
        // Depth 0 names the CNode itself as the destination.
        let root = SlotRef {
            root: process_slot::CNODE,
            index: 0,
            depth: 0,
        };
        for table in self.slots + 1..self.slots + TABLE_SLOTS {
            untyped::retype(self.slots, object::PAGE_TABLE, 0, root, table, 1)?;
            match vspace::map_page_table(table, process_slot::VSPACE, self.address) {
                Ok(()) => {}
                // Every level is there.
                Err(e) if e.0 == error::DELETE_FIRST => return slot(table).delete(),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// A channel in place `place` to the server that `server` calls, a
    /// capability the program's parent made for it, receiving into `buffer`.
    /// Waits for the server to take it, as a call does.
    pub fn open<'r>(
        &'r self,
        place: usize,
        server: usize,
        buffer: &'r mut [u64],
    ) -> Result<Channel<'r>, Error> {
        let gives = [Give::copy(server)];
        let (end, release, _) = self.ask(place, parent::OPEN_CHANNEL, &[], &gives)?;
        // SAFETY: `ask` mapped both rings for this end alone, until `release`
        // is dropped, which the channel does last.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);

        let taken = endpoint::call(server, label::IN_RING, &[], &[], &mut [])?;
        match taken.info.label() {
            label::IN_RING => Ok(channel),
            _ => Err(Error::Refused),
        }
    }

    /// Ask the parent for an end of a channel, by a call with `label`,
    /// `words` and `gives`, and map it in place `place`. Also what to do when
    /// it isn't used any more, and word 1 of the answer.
    fn ask(
        &self,
        place: usize,
        label: usize,
        words: &[usize],
        gives: &[Give],
    ) -> Result<(End, Release, usize), Error> {
        assert!(place < self.places, "channels: no such place");
        let first = self.slots + TABLE_SLOTS + place * PLACE_SLOTS;

        // The thread's own receive window is put back afterwards.
        let buffer = ipc_buffer();
        let window = (
            buffer.receive_cnode,
            buffer.receive_index,
            buffer.receive_count,
        );
        endpoint::set_receive_window(process_slot::CNODE, first, CAPABILITIES);
        let mut out = [0; 2];
        let reply = endpoint::call(process_slot::PARENT, label, words, gives, &mut out);
        endpoint::set_receive_window(window.0, window.1, window.2);

        let reply = reply?;
        if reply.info.label() != 0 || reply.info.length() == 0 {
            return Err(Error::Refused);
        }
        let release = Release {
            run: close,
            with: [out[0], first],
        };
        if reply.info.extra_caps() != CAPABILITIES {
            return Err(Error::Refused);
        }
        let end = self.map(place, first)?;
        Ok((end, release, out[1]))
    }

    /// Map the end of a channel whose capabilities are in the slots from
    /// `first`, in place `place`.
    fn map(&self, place: usize, first: usize) -> Result<End, sys::Error> {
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

/// Slot `index` of this program.
fn slot(index: usize) -> SlotRef {
    SlotRef::new(process_slot::CNODE, index)
}

/// End the use of channel `id`, whose capabilities are in the slots from
/// `first`: without them nothing of it is mapped. Then tell the parent.
fn close([id, first]: [usize; 2]) {
    for at in first..first + CAPABILITIES {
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

/// The channels of a server's clients, for `Listener::run`: up to `N` at once,
/// in the places of a room. The clients of a server with no place left call
/// it through the kernel.
///
/// The parent gives a server one notification for all of them, which this
/// binds to the thread that accepts the first one.
pub struct Acceptor<'r, const N: usize> {
    room: &'r Room,
    /// What each place's channel receives into, while there is none.
    buffers: [Option<&'r mut [u64]>; N],
    /// What tells the channel in each place apart: `ClientChannel::hang_up`.
    hang_ups: [usize; N],
    is_bound: bool,
}

impl<'r, const N: usize> Acceptor<'r, N> {
    /// In the first `N` places of `room`, receiving into `buffers`: a client's
    /// longest call is as long as one of them.
    pub fn new(room: &'r Room, buffers: [&'r mut [u64]; N]) -> Self {
        assert!(N <= room.places);
        Acceptor {
            room,
            buffers: buffers.map(Some),
            hang_ups: [0; N],
            is_bound: false,
        }
    }

    /// The parent's end of the channel that the client with `badge` opened,
    /// in place `place`.
    fn ask(&mut self, place: usize, badge: usize) -> Result<(End, Release, usize), Error> {
        let asked = self
            .room
            .ask(place, parent::ACCEPT_CHANNEL, &[badge], &[])?;
        if !self.is_bound {
            tcb::bind_notification(process_slot::TCB, asked.0.notification)?;
            self.is_bound = true;
        }
        Ok(asked)
    }
}

impl<'r, const N: usize> Channels<'r> for Acceptor<'r, N> {
    fn accept(&mut self, badge: usize) -> Option<ClientChannel<'r>> {
        let place = self.buffers.iter().position(Option::is_some)?;
        let (end, release, hang_up) = self.ask(place, badge).ok()?;
        let buffer = self.buffers[place].take()?;
        self.hang_ups[place] = hang_up;
        // SAFETY: as in `Room::open`.
        let channel = unsafe { Channel::new(end, buffer) }.releasing(release);
        Some(ClientChannel {
            badge,
            channel,
            hang_up,
        })
    }

    fn ended(&mut self, client: ClientChannel<'r>) {
        let mut hang_ups = self.hang_ups.iter();
        let place = hang_ups.position(|&hang_up| hang_up == client.hang_up);
        let buffer = client.channel.into_buffer();
        if let Some(place) = place {
            self.hang_ups[place] = 0;
            self.buffers[place] = Some(buffer);
        }
    }
}
