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
mod clients;
mod echo;
mod hostile;
mod later;
mod measure;
mod messages;
mod opened;
mod supervisor;

pub use calls::{check_calls, is_exception, measure_methods, record};
pub use capabilities::check_capabilities;
pub use capnp::check_capnp;
pub use clients::check_many_clients;
pub use echo::{check_echo_service, check_word_echo};
pub use hostile::{Random, check_hostile};
pub use later::{Place, check_later};
pub use measure::{measure_calls, measure_transfer, microseconds, time};
pub use messages::check_messages;
pub use opened::{check_opened, settled_use, wait_until_used, with_channel};
pub use supervisor::check_supervisor_channel;

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use sap_channel::{Capabilities, Channel, End, MAX_CAPABILITIES, SLOT_BITS, signal};
use sap_loader::{self as loader, Give, LAUNCH, Launch, Parent, Slots};
use sap_process::process_slot;
use sap_ring::pages::{Frames, MAX_PAGES, Sender};
use sap_ring::{Layout as RingLayout, PAGE};
use sap_rt::abi::{object, rights};
use sap_rt::addresses::Addresses;
use sap_rt::{endpoint, mapping, notification, slots, startup, tcb, untyped};

use crate::processes::{Mode, PEER, peer_bootstrap};
use crate::rt::{SPAWN_SLOTS, spawn};
use crate::{Env, expect, slot, untyped_at_least};

/// Where a peer maps frames it receives by page transfer, from the start of its free
/// addresses, where its channel is.
const TRANSFER_OFFSET: usize = 0x10_0000;

/// How many slots one check uses.
const SLOTS: usize = 640;

/// What a check makes a peer, a channel and the threads for them from. Revoking the memory
/// (`disconnect`) removes them all.
struct Resources {
    parent: Parent,
    slots: Slots,
    /// Where any of it is mapped. The first is for the loader (`Parent::scratch`).
    addresses: Vec<Addresses>,
    /// The CPU that the peer runs on; none is check's own.
    cpu: Option<usize>,
}

/// How many resources there were, so that the peers take turns on the CPUs.
static TAKEN: AtomicUsize = AtomicUsize::new(0);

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
/// `resources`, so `disconnect` removes the peer and the channel; only one is
/// connected at a time.
fn connect_peer<'b>(
    resources: &mut Resources,
    mode: Mode,
    data_pages: usize,
    buffer: &'b mut [u64],
) -> Connection<'b> {
    let Resources {
        parent,
        slots,
        addresses,
        cpu,
    } = resources;
    let mut take = || {
        slots.next += 1;
        slots.next - 1
    };
    // A notification each, and a badged capability to signal the other.
    let (mine, theirs, my_bell, their_bell) = (take(), take(), take(), take());
    expect(
        "notification",
        untyped::retype(parent.untyped, object::NOTIFICATION, 0, slot(mine), 1),
        Ok(()),
    );
    expect(
        "notification",
        untyped::retype(parent.untyped, object::NOTIFICATION, 0, slot(theirs), 1),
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
        untyped::retype(parent.untyped, object::ENDPOINT, 0, slot(parent_ep), 1),
        Ok(()),
    );
    expect(
        "watcher's reply object",
        untyped::retype(parent.untyped, object::REPLY, 0, slot(watch_reply), 1),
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
        untyped::retype(parent.untyped, object::ENDPOINT, 0, slot(ep), 1),
        Ok(()),
    );
    expect(
        "reply object",
        untyped::retype(parent.untyped, object::REPLY, 0, slot(reply), 1),
        Ok(()),
    );

    // The CNodes capabilities travel through: each side takes from its own,
    // and may only put into the other's.
    let (mine_in, theirs_in) = (take(), take());
    let (put_mine, put_theirs) = (take(), take());
    for (cnode, put) in [(mine_in, put_mine), (theirs_in, put_theirs)] {
        let made = untyped::retype(parent.untyped, object::CNODE, SLOT_BITS, slot(cnode), 1);
        expect("capabilities' CNode", made, Ok(()));
        let put_only = slot(put).copy_from(slot(cnode), rights::WRITE);
        expect("put-only capability", put_only, Ok(()));
    }
    let landing = slots.next;
    slots.next += MAX_CAPABILITIES;

    let (bootstrap, len) = peer_bootstrap(mode, data_pages);
    let imports = [
        (slot(ep), Give::Copy(rights::READ)),
        (slot(theirs), Give::Copy(rights::READ)),
        (slot(my_bell), Give::Copy(rights::WRITE)),
        (slot(reply), Give::Copy(rights::ALL)),
        (slot(theirs_in), Give::Copy(rights::ALL)),
        (slot(put_mine), Give::Copy(rights::WRITE)),
    ];
    let launch = Launch {
        priority: startup::priority(),
        parent_endpoint: Some(parent_ep),
        imports: &imports,
        bootstrap: &bootstrap[..len],
        cpu: *cpu,
        ..LAUNCH
    };
    let peer = loader::load(PEER, parent, slots, &launch).expect("load the peer");
    let handler = tcb::set_fault_handler(peer.tcb, Some(parent_ep));
    expect("fault handler", handler, Ok(()));

    let ring_pages = RingLayout::new(0, data_pages).pages();
    let place = Addresses::new(2 * ring_pages).expect("addresses for the rings");
    let out = RingLayout::new(place.start(), data_pages);
    let back = RingLayout::new(place.page(ring_pages), data_pages);
    let there = peer.addresses.start;
    let (ro, rw) = (rights::READ, rights::READ | rights::WRITE);
    // Each page is writable only by the side that owns its contents: check
    // produces on `out` and consumes on `back`.
    for (layout, check_produces) in [(out, true), (back, false)] {
        for i in 0..layout.pages() {
            let (frame, copy) = (slots.next, slots.next + 1);
            slots.next += 2;
            expect(
                "ring page",
                untyped::retype(parent.untyped, object::FRAME_4K, 0, slot(frame), 1),
                Ok(()),
            );
            expect(
                "copy for the peer",
                slot(copy).copy_from(slot(frame), rights::ALL),
                Ok(()),
            );
            let check_writes = layout.producer_writes(i) == check_produces;
            let (here_rights, there_rights) = if check_writes { (rw, ro) } else { (ro, rw) };
            let at = layout.base + i * PAGE;
            expect("map here", mapping::map(frame, at, here_rights), Ok(()));
            let at = there + (at - place.start());
            peer.map_frame(parent, slots, copy, at, there_rights)
                .expect("map for the peer");
        }
    }
    addresses.push(place);
    for page in [0, MAX_PAGES - 1] {
        peer.map_tables(parent, slots, there + TRANSFER_OFFSET + page * PAGE)
            .expect("page tables for transfers");
    }

    let watcher = slots.next;
    slots.next += SPAWN_SLOTS;
    let args = [parent_ep, watcher, 0];
    addresses.push(spawn(parent.untyped, watcher, watch, args));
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

/// Remove the peer, the channel and everything else made from `resources`, and give the
/// slots and addresses back.
fn disconnect(resources: Resources) {
    let untyped = resources.parent.untyped;
    expect("revoke", slot(untyped).revoke(), Ok(()));
    slots::free_range(resources.slots.end - SLOTS, SLOTS);
}

/// `MAX_PAGES` frames for sending by page transfer, and where they are.
fn transfer_sender(resources: &mut Resources) -> (Sender, Frames) {
    let first = resources.slots.next;
    resources.slots.next += MAX_PAGES;
    let from = resources.parent.untyped;
    let made = untyped::retype(from, object::FRAME_4K, 0, slot(first), MAX_PAGES);
    expect("transfer frames", made, Ok(()));

    let place = Addresses::new(MAX_PAGES).expect("addresses for the frames");
    let frames = Frames {
        cnode: process_slot::CNODE,
        first,
        vspace: process_slot::VSPACE,
        base: place.start(),
    };
    resources.addresses.push(place);
    // SAFETY: fresh, unmapped frames with no other capabilities, and addresses that are
    // `resources`' own, with their page tables.
    (unsafe { Sender::new(frames) }, frames)
}

/// Untyped memory, slots and an address for the channel checks.
fn channel_resources(info: &Env) -> Resources {
    let first = slots::alloc_range(SLOTS).expect("slots");
    let scratch = Addresses::new(1).expect("an address");
    let parent = Parent {
        cnode: process_slot::CNODE,
        vspace: process_slot::VSPACE,
        asid_pool: info.asid_pool,
        authority: process_slot::TCB,
        untyped: untyped_at_least(info, 21),
        scratch: scratch.start(),
        user_end: info.user_end,
        timer_hz: info.timer_hz,
        cpus: info.cpus,
        flags: info.flags,
    };
    let slots = Slots {
        next: first,
        end: first + SLOTS,
    };
    Resources {
        parent,
        slots,
        addresses: vec![scratch],
        cpu: Some(TAKEN.fetch_add(1, Ordering::Relaxed) % info.cpus),
    }
}
