//! Channels between processes (`sap-channel`): `echo` checks messages of
//! words and Cap'n Proto over them, `messages` their length, their order and
//! their end, `capabilities` the capabilities that come with them, `hostile`
//! what a process that breaks the rules can do, and `measure` what a round
//! trip costs, beside page transfer. `calls` checks calls (`sap-rpc`),
//! `opened` channels the supervisor makes, and `capnp` Cap'n Proto on its own.
//! This file sets a channel up with a `peer`.

mod calls;
mod capabilities;
mod capnp;
mod echo;
mod hostile;
mod measure;
mod messages;
mod opened;

pub use calls::{check_calls, measure_methods};
pub use capabilities::check_capabilities;
pub use capnp::check_capnp;
pub use echo::{check_echo_service, check_word_echo};
pub use hostile::check_hostile;
pub use measure::{measure_calls, measure_transfer};
pub use messages::check_messages;
pub use opened::check_opened;

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, SLOT_BITS, signal};
use sap_loader::{self as loader, Give, LAUNCH, Launch, Parent, Slots};
use sap_process::process_slot;
use sap_ring::pages::{Frames, MAX_PAGES, Sender};
use sap_ring::{Layout as RingLayout, PAGE};
use sap_rt::abi::{attr, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::{endpoint, notification, slots, tcb, untyped, vspace};

use crate::processes::{Mode, PEER, peer_bootstrap};
use crate::rt::{SPAWN_SLOTS, spawn};
use crate::{Env, expect, slot, untyped_at_least};

/// Where a peer maps its channel, and where check does.
const CHANNEL_THERE: usize = 0x20_0000_0000;
const CHANNEL_HERE: usize = 0x28_0000_0000;

/// Where a peer maps frames it receives by page transfer.
const TRANSFER_THERE: usize = CHANNEL_THERE + 0x10_0000;
/// Where check maps the frames it sends by page transfer.
const TRANSFER_HERE: usize = 0x2c_0000_0000;

/// Where the stack of the thread that watches a peer is (`watch`).
const WATCHER: usize = 0x30_0000_0000;

/// How many slots one check uses.
const SLOTS: usize = 640;

/// A channel to a peer, and the peer's endpoint for page transfers.
struct Connection<'b> {
    channel: Channel<'b>,
    ep: usize,
    /// Tells the peer that check is gone.
    hang_up: usize,
}

/// Load a peer in `mode` and connect it by a channel of two rings with
/// `data_pages` data pages each, whose messages arrive in `buffer`. The peer's
/// end, by a fault or an exit, hangs the channel up. Everything is made from
/// `parent.untyped`, so `disconnect` removes the peer and the channel; only
/// one is connected at a time.
fn connect_peer<'b>(
    parent: &Parent,
    slots: &mut Slots,
    mode: Mode,
    data_pages: usize,
    buffer: &'b mut [u64],
) -> Connection<'b> {
    let here = CHANNEL_HERE;
    let in_root = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    let mut take = || {
        slots.next += 1;
        slots.next - 1
    };
    // A notification each, and a badged capability to signal the other.
    let (mine, theirs, my_bell, their_bell) = (take(), take(), take(), take());
    expect(
        "notification",
        untyped::retype(parent.untyped, object::NOTIFICATION, 0, in_root, mine, 1),
        Ok(()),
    );
    expect(
        "notification",
        untyped::retype(parent.untyped, object::NOTIFICATION, 0, in_root, theirs, 1),
        Ok(()),
    );
    expect(
        "my doorbell",
        slot(my_bell).mint_from(slot(mine), rights::WRITE, signal::DOORBELL),
        Ok(()),
    );
    expect(
        "their doorbell",
        slot(their_bell).mint_from(slot(theirs), rights::WRITE, signal::DOORBELL),
        Ok(()),
    );

    // The peer's parent capability and fault handler, which `watch` receives
    // on, and what it signals when the peer ends, in consecutive slots.
    let (parent_ep, watch_reply, hang_up) = (take(), take(), take());
    expect(
        "parent endpoint",
        untyped::retype(parent.untyped, object::ENDPOINT, 0, in_root, parent_ep, 1),
        Ok(()),
    );
    expect(
        "watcher's reply object",
        untyped::retype(parent.untyped, object::REPLY, 0, in_root, watch_reply, 1),
        Ok(()),
    );
    expect(
        "hang-up signal",
        slot(hang_up).mint_from(slot(mine), rights::WRITE, signal::HANG_UP),
        Ok(()),
    );
    let hang_up_theirs = take();
    expect(
        "the other hang-up signal",
        slot(hang_up_theirs).mint_from(slot(theirs), rights::WRITE, signal::HANG_UP),
        Ok(()),
    );

    // An endpoint the peer receives page transfers on, and a reply object
    // for it to answer them with.
    let (ep, reply) = (take(), take());
    expect(
        "endpoint",
        untyped::retype(parent.untyped, object::ENDPOINT, 0, in_root, ep, 1),
        Ok(()),
    );
    expect(
        "reply object",
        untyped::retype(parent.untyped, object::REPLY, 0, in_root, reply, 1),
        Ok(()),
    );

    // The CNodes capabilities travel through: each side takes from its own,
    // and may only put into the other's.
    let (mine_in, theirs_in) = (take(), take());
    let (put_mine, put_theirs) = (take(), take());
    for (cnode, put) in [(mine_in, put_mine), (theirs_in, put_theirs)] {
        let made = untyped::retype(parent.untyped, object::CNODE, SLOT_BITS, in_root, cnode, 1);
        expect("capabilities' CNode", made, Ok(()));
        let put_only = slot(put).copy_from(slot(cnode), rights::WRITE);
        expect("put-only capability", put_only, Ok(()));
    }
    let landing = slots.next;
    slots.next += MAX_CAPABILITIES;

    let (bootstrap, len) = peer_bootstrap(mode, data_pages);
    let imports = [
        (ep, Give::Copy(rights::READ)),
        (theirs, Give::Copy(rights::READ)),
        (my_bell, Give::Copy(rights::WRITE)),
        (reply, Give::Copy(rights::ALL)),
        (theirs_in, Give::Copy(rights::ALL)),
        (put_mine, Give::Copy(rights::WRITE)),
    ];
    let launch = Launch {
        priority: 255,
        parent_endpoint: Some(parent_ep),
        imports: &imports,
        bootstrap: &bootstrap[..len],
        ..LAUNCH
    };
    let peer = loader::load(PEER, parent, slots, &launch).expect("load the peer");
    let handler = tcb::set_fault_handler(peer.tcb, Some(parent_ep));
    expect("fault handler", handler, Ok(()));

    let out = RingLayout::new(here, data_pages);
    let back = RingLayout::new(here + out.pages() * PAGE, data_pages);
    let offset = CHANNEL_THERE.wrapping_sub(here);
    let (ro, rw) = (rights::READ, rights::READ | rights::WRITE);
    // Each page is writable only by the side that owns its contents: check
    // produces on `out` and consumes on `back`.
    for (layout, check_produces) in [(out, true), (back, false)] {
        for i in 0..layout.pages() {
            let (frame, copy) = (slots.next, slots.next + 1);
            slots.next += 2;
            expect(
                "ring page",
                untyped::retype(parent.untyped, object::FRAME_4K, 0, in_root, frame, 1),
                Ok(()),
            );
            expect(
                "copy for the peer",
                slot(copy).copy_from(slot(frame), rights::ALL),
                Ok(()),
            );
            let check_writes = layout.producer_writes(i) == check_produces;
            let va = layout.base + i * PAGE;
            let new_table = || {
                let table = slots::alloc().expect("slot");
                untyped::retype(parent.untyped, object::PAGE_TABLE, 0, in_root, table, 1)
                    .map(|()| table)
            };
            let mapped = vspace::map_frame_with_tables(
                frame,
                process_slot::VSPACE,
                va,
                if check_writes { rw } else { ro },
                attr::EXECUTE_NEVER,
                new_table,
            );
            expect("map here", mapped, Ok(()));
            peer.map_frame(
                parent,
                slots,
                copy,
                va.wrapping_add(offset),
                if check_writes { ro } else { rw },
            )
            .expect("map for the peer");
        }
    }
    peer.map_tables(parent, slots, TRANSFER_THERE)
        .expect("page tables for transfers");

    let watcher = slots.next;
    slots.next += SPAWN_SLOTS;
    let args = [parent_ep, watcher, 0];
    spawn(parent.untyped, watcher, WATCHER, watch, args);
    peer.start().expect("start the peer");

    let end = End {
        inbound: back,
        outbound: out,
        doorbell: their_bell,
        notification: mine,
        capabilities: Some(Capabilities {
            space: process_slot::CNODE,
            inbound: mine_in,
            outbound: put_theirs,
            landing,
        }),
    };
    // SAFETY: both rings are mapped here with the rights each end needs,
    // and this is the only channel made of them.
    let channel = unsafe { Channel::new(end, buffer) };
    Connection {
        channel,
        ep,
        hang_up: hang_up_theirs,
    }
}

/// A thread, `thread` its TCB, that hangs a channel up when its peer ends:
/// receives on `ep`, where the peer's fault or exit arrives, with the reply
/// object in the slot after it, and signals the capability in the next.
extern "C" fn watch(ep: usize, thread: usize, _: usize) -> ! {
    let (reply, hang_up) = (ep + 1, ep + 2);
    let _ = endpoint::recv(ep, reply, &mut []);
    let _ = notification::signal(hang_up);
    loop {
        let _ = tcb::suspend(thread);
    }
}

/// Remove the peer, the channel and everything else made from
/// `parent.untyped`, and free `slots`.
fn disconnect(parent: &Parent, slots: Slots) {
    expect("revoke", slot(parent.untyped).revoke(), Ok(()));
    slots::free_range(slots.end - SLOTS, SLOTS);
}

/// `MAX_PAGES` frames in slots from `first`, for sending by page transfer
/// from `TRANSFER_HERE`; each is mapped once there, so the page tables
/// exist, then unmapped.
fn transfer_sender(parent: &Parent, slots: &mut Slots) -> (Sender, usize) {
    let in_root = SlotRef {
        root: process_slot::CNODE,
        index: 0,
        depth: 0,
    };
    let first = slots.next;
    slots.next += MAX_PAGES;
    expect(
        "transfer frames",
        untyped::retype(
            parent.untyped,
            object::FRAME_4K,
            0,
            in_root,
            first,
            MAX_PAGES,
        ),
        Ok(()),
    );
    for i in 0..MAX_PAGES {
        let new_table = || {
            slots.next += 1;
            untyped::retype(
                parent.untyped,
                object::PAGE_TABLE,
                0,
                in_root,
                slots.next - 1,
                1,
            )
            .map(|()| slots.next - 1)
        };
        let va = TRANSFER_HERE + i * PAGE;
        expect(
            "map once",
            vspace::map_frame_with_tables(
                first + i,
                process_slot::VSPACE,
                va,
                rights::READ,
                attr::EXECUTE_NEVER,
                new_table,
            ),
            Ok(()),
        );
        expect("unmap", vspace::unmap_frame(first + i), Ok(()));
    }
    let frames = Frames {
        cnode: process_slot::CNODE,
        first,
        vspace: process_slot::VSPACE,
        base: TRANSFER_HERE,
    };
    // SAFETY: fresh, unmapped frames with no other capabilities, and an
    // address range nothing else in check uses, with its tables in place.
    (unsafe { Sender::new(frames) }, first)
}

/// Untyped memory and slots for the channel checks; revoking the memory
/// removes every peer and channel made from it.
fn channel_resources(info: &Env) -> (Parent, Slots) {
    let first = slots::alloc_range(SLOTS).expect("slots");
    let parent = Parent {
        cnode: process_slot::CNODE,
        vspace: process_slot::VSPACE,
        asid_pool: info.asid_pool,
        authority: process_slot::TCB,
        untyped: untyped_at_least(info, 20),
        scratch: 0x38_0000_0000,
        timer_hz: info.timer_hz,
        flags: info.flags,
    };
    (
        parent,
        Slots {
            next: first,
            end: first + SLOTS,
        },
    )
}
