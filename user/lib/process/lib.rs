//! The process ABI: what a parent gives a process it starts, other than
//! the root task, which the kernel starts with its boot information
//! (`sap_abi::root_task::BootInfo`). A startup record and the bootstrap message, in
//! read-only pages whose address is its first argument; fixed slots for the
//! process's own objects, then its imports; and the calls a process makes
//! on its parent. The kernel knows none of it: parents and the runtime
//! agree on it between themselves, so it is userspace's, like seL4's
//! `sel4runtime` conventions.

#![no_std]

use sap_abi::{AddressRange, SlotRange};

/// Slots of every process's CNode that its parent fills, other than the
/// root task's (`sap_abi::root_task::slot`). The process's imports follow, in
/// `Startup::imports`.
pub mod process_slot {
    pub const NULL: usize = 0;
    /// The process's main thread.
    pub const TCB: usize = 1;
    /// The process's CNode, guarded so that slot numbers are capability
    /// addresses.
    pub const CNODE: usize = 2;
    pub const VSPACE: usize = 3;
    /// Spare untyped memory, the process's own to make objects from. Empty
    /// if it has none.
    pub const UNTYPED: usize = 4;
    /// An endpoint to the process's parent, whoever started it: it reports
    /// its exit there and asks which component a client is (`parent`).
    /// Empty if nobody listens.
    pub const PARENT: usize = 5;
    /// The frame of the main thread's IPC buffer.
    pub const IPC_BUFFER: usize = 6;
    /// The capability to the process's memory account
    /// (`interfaces/system/memory.capnp`), if its parent gives it one; empty
    /// otherwise.
    pub const ACCOUNT: usize = 7;
    /// The first slot of the process's imports.
    pub const FIRST_IMPORT: usize = 8;
}

// What a process has in common with the root task is in the same slots, so the
// runtime finds it in both.
const _: () = {
    use sap_abi::root_task::slot;
    assert!(process_slot::TCB == slot::TCB && process_slot::CNODE == slot::CNODE);
    assert!(process_slot::VSPACE == slot::VSPACE);
    assert!(process_slot::IPC_BUFFER == slot::IPC_BUFFER);
};

/// Labels of the calls a process makes on its `process_slot::PARENT`
/// endpoint. A parent is normally also the process's fault handler, on
/// the same endpoint, so fault labels (`sap_abi::fault`) arrive there too; these
/// don't collide with them.
pub mod parent {
    /// The process is done: word 0 is its exit code, 0 for success. No
    /// reply comes.
    pub const EXIT: usize = 0x100;
    /// The exit code of a program that panicked, as Rust programs have it
    /// elsewhere.
    pub const PANICKED: usize = 101;
    /// A call asking which component a client of the process's exports
    /// is: word 0 is the badge its calls arrive with. The reply's label is
    /// 0 and its words are the name's length in bytes, then the name's
    /// bytes packed little-endian; label `NO_SUCH_CLIENT` if the badge
    /// isn't a client of the caller's exports.
    pub const CLIENT: usize = 0x101;
    pub const NO_SUCH_CLIENT: usize = 1;
    /// A call for a channel to the server of an export: with it goes any
    /// capability to call that server, from wherever the process has it, which
    /// may pass capabilities both ways. The reply's label is 0, its word 0 the
    /// channel's number, and with it comes a capability to call the server with
    /// on this channel, which gives access to nothing else; or its label is
    /// `NO_CHANNEL`, if the parent won't make one, or not a second one.
    ///
    /// The process's end waits on a notification of its own, or, if word 0 is
    /// `ON_NOTIFICATION`, on the process's (`NOTIFICATION`), like all that a server listens
    /// to. Word 1 of the reply is the signal that says that the server is gone, there.
    ///
    /// The process then takes its end (`TAKE_END`) and can use it. The server hears of
    /// the channel by a signal (`sap_channel::signal::OPENED`), or by a call on that
    /// capability (`sap_rpc::label::IN_RING`), whose answer says whether it took it.
    pub const OPEN_CHANNEL: usize = 0x102;
    pub const ON_NOTIFICATION: u64 = 1;
    /// A call for the process's end of the channel it opened, whose number is
    /// word 0. The reply's label is 0, its word 0 that number, and its
    /// capabilities the end (`channel`); or its label is `NO_CHANNEL`.
    pub const TAKE_END: usize = 0x106;
    /// A call by a server for a channel to it that it hasn't accepted or closed yet. The
    /// reply's label is 0, its word 0 the badge its client calls with; or its label is
    /// `NO_CHANNEL`, if there is none.
    pub const NEXT_CHANNEL: usize = 0x109;
    /// A call for the other end, by the server: word 0 is the badge its
    /// client calls with. The reply is that of `TAKE_END`, and its word 1
    /// the bit of the server's notification that says that the client is
    /// gone. All the server's channels signal the same notification.
    pub const ACCEPT_CHANNEL: usize = 0x103;
    /// A call by the server, after that, for what it receives the client's calls
    /// into: word 0 is the channel's number. The reply's label is 0, and with it come
    /// `channel::BUFFER_PAGES` frames, which nobody else has, or its label is
    /// `NO_CHANNEL`. They are the client's to pay for, as all of the channel is, and
    /// there until this end is closed.
    pub const TAKE_BUFFER: usize = 0x108;
    pub const NO_CHANNEL: usize = 1;
    /// A call that says that the process doesn't use its end of a channel
    /// any more, once nothing of it is mapped: word 0 is its number. The
    /// other end hears that this one is gone. A server closes one that it can't accept,
    /// too: its number is the badge's distance from `CONNECTION_BADGES`.
    pub const CLOSE_CHANNEL: usize = 0x104;
    /// A call asking what a capability is, which goes with it: for a server
    /// that is passed a capability and must know that calling it is safe, as
    /// only whoever receives on an endpoint can tell what leads there. The
    /// reply's label is 0, and its word 0 the id of the interface it is for, if
    /// it is one the parent serves; or its label is `NOT_MINE`.
    pub const INTERFACE: usize = 0x105;
    pub const NOT_MINE: usize = 1;
    /// A call for the process's notification, the one that all channels to its exports
    /// signal, and the parent when there is a new one, or the process is to finish
    /// (`sap_channel::signal`). The process may have it signalled too, for example
    /// by a timer: a thread that waits for calls can wait for only one notification
    /// besides. The reply's label is 0, and with it comes the capability; or its label is
    /// `NO_NOTIFICATION`, if there is no memory for it.
    pub const NOTIFICATION: usize = 0x107;
    pub const NO_NOTIFICATION: usize = 1;
    /// The longest name a `CLIENT` reply carries.
    pub const MAX_NAME: usize = 64;
    /// The badges of the clients of a process's exports start here; a server
    /// minting capabilities to its own endpoint uses badges below, enough for
    /// one that never uses a badge twice. From bit `EXPORT_SHIFT`, they have the
    /// number of the export (`export_called`), and from bit `PART_SHIFT` that of the part
    /// of it (`part_called`). Below that, each has a number that no other ever had.
    pub const ROUTE_BADGES: u64 = 1 << 63;
    pub const EXPORT_SHIFT: u32 = 56;
    pub const PART_SHIFT: u32 = 40;
    /// How many exports a component may have.
    pub const MAX_EXPORTS: usize = 64;
    /// Among those, the badges of capabilities to call a server on a channel
    /// (`OPEN_CHANNEL`) start here. They are to the connection, not to anything
    /// the server has: it answers `sap_rpc`'s calls on them only.
    pub const CONNECTION_BADGES: u64 = 3 << 62;

    const _: () = assert!(
        ROUTE_BADGES | ((MAX_EXPORTS as u64) << EXPORT_SHIFT) == CONNECTION_BADGES,
        "the badges of clients of the last export end where those of connections start"
    );

    /// Which of a process's exports a call with `badge` is for, by its place among
    /// those the program declares; none if it came through a capability of the
    /// process's own, or one to a connection.
    pub const fn export_called(badge: u64) -> Option<usize> {
        if badge < ROUTE_BADGES || badge >= CONNECTION_BADGES {
            return None;
        }
        Some(((badge - ROUTE_BADGES) >> EXPORT_SHIFT) as usize)
    }

    /// Which part of that export the call is for, if it is for one: 0 for all of it, which
    /// is all there is unless the program declares that the export has parts.
    pub const fn part_called(badge: u64) -> u16 {
        (badge >> PART_SHIFT) as u16
    }
}

/// An end of a channel (`sap-channel`) as a parent gives it to a process:
/// what each capability is, by its place among those of the reply to
/// `parent::TAKE_END` and `parent::ACCEPT_CHANNEL`.
pub mod channel {
    /// The data pages of each of the two rings, and all pages of one, in the
    /// order of `sap_ring::Layout`. Each is a frame to map, with no more
    /// rights than this end should have.
    pub const DATA_PAGES: usize = 4;
    pub const RING_PAGES: usize = DATA_PAGES + 2;
    /// The first page of the ring this end reads, and of the one it writes.
    pub const INBOUND: usize = 0;
    pub const OUTBOUND: usize = RING_PAGES;
    /// This end's notification, to wait on and signal, and the signal to the
    /// other's.
    pub const NOTIFICATION: usize = 2 * RING_PAGES;
    pub const DOORBELL: usize = NOTIFICATION + 1;
    /// The CNode that capabilities to this end travel through, and the one it
    /// may only put them into.
    pub const TAKE_FROM: usize = NOTIFICATION + 2;
    pub const PUT_INTO: usize = NOTIFICATION + 3;
    pub const CAPABILITIES: usize = NOTIFICATION + 4;

    /// The pages a server receives a client's calls into (`parent::TAKE_BUFFER`): as
    /// long as its longest call.
    pub const BUFFER_PAGES: usize = 2;
}

/// `Startup::flags`.
pub mod startup_flags {
    /// User mode may use CHERI capabilities.
    pub const CHERI: usize = 1 << 0;
}

/// What a process's parent tells it at startup, in a read-only page whose
/// address arrives in its first argument register. The bootstrap message
/// follows the record, `BOOTSTRAP_OFFSET` bytes in, continuing into as many
/// read-only pages after it as it needs, mapped contiguously.
#[repr(C)]
pub struct Startup {
    /// Ticks per second of the time counter.
    pub timer_hz: u64,
    /// How many CPUs the machine has, for the program to spread its threads over. They are
    /// numbered from 0 on.
    pub cpus: usize,
    /// What the machine offers (`startup_flags`).
    pub flags: usize,
    /// The priority of the process's thread, for others that it starts.
    pub priority: usize,
    pub ipc_buffer: usize,
    pub stack: AddressRange,
    /// Addresses in whole pages, with nothing mapped at them, for the process to use.
    pub addresses: AddressRange,
    /// Every address a program may use is below this, for processes that this one starts.
    pub user_end: usize,
    /// log2 of the number of slots in the process's CNode.
    pub cnode_radix: usize,
    /// The capabilities the bootstrap message refers to, in order.
    pub imports: SlotRange,
    /// Empty slots the process may use.
    pub free: SlotRange,
    /// Length in bytes of the bootstrap message: a Cap'n Proto message in
    /// the flat (single-segment) encoding, starting at `BOOTSTRAP_OFFSET`.
    /// Its root struct is the program's imports.
    pub bootstrap_len: usize,
}

/// Where the bootstrap message starts in the startup page.
pub const BOOTSTRAP_OFFSET: usize = 128;

const _: () = assert!(core::mem::size_of::<Startup>() <= BOOTSTRAP_OFFSET);
