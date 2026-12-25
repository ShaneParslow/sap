//! Capabilities in messages.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, object, rights};
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::{endpoint, notification, println, sys};

use crate::support::{
    CNODE, addresses, fails, make, ok, slot, spawn, try_retype, untyped_at_least,
};

/// The keeper's receive window and what it last received.
static KEEP_CNODE: AtomicUsize = AtomicUsize::new(CNODE);
static KEEP_INDEX: AtomicUsize = AtomicUsize::new(0);
static KEEP_COUNT: AtomicUsize = AtomicUsize::new(0);
static KEPT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// How many slots the keeper's window has at most.
const WINDOW_SLOTS: usize = 10;

/// A message with this label is answered by moving the first capability
/// received back to the caller.
const RETURN_IT: usize = 2;

/// Receive on `ep` into the window in the KEEP_ statics and record how
/// many capabilities arrived.
extern "C" fn keeper(ep: usize, reply: usize, _: usize) -> ! {
    loop {
        let index = KEEP_INDEX.load(Ordering::Relaxed);
        let count = KEEP_COUNT.load(Ordering::Relaxed);
        let cnode = KEEP_CNODE.load(Ordering::Relaxed);
        endpoint::set_receive_window(SlotRef::new(cnode, index), count);

        let Ok(m) = endpoint::recv(ep, reply, &mut []) else {
            continue;
        };
        KEPT.store(m.info.extra_caps(), Ordering::Relaxed);

        if m.info.label() == RETURN_IT {
            let back = [Give::moved(index)];
            let _ = endpoint::reply(reply, 0, &[], &back);
        } else {
            let _ = endpoint::reply(reply, 0, &[], &[]);
        }
    }
}

fn kept() -> usize {
    KEPT.load(Ordering::Relaxed)
}

/// Whether slot `index` holds a capability.
fn filled(index: usize) -> bool {
    slot(index).identify().is_ok()
}

/// Empty the keeper's window, from slot `window` on.
fn clear(window: usize) {
    for i in 0..WINDOW_SLOTS {
        let _ = slot(window + i).delete();
    }
}

/// Copies and moves into a receive window, the grant right, a window too
/// small or already occupied, and replies that carry capabilities (with and
/// without GRANT_REPLY).
pub fn capabilities(info: &BootInfo) {
    let base = info.empty.start + 160;
    let parent = untyped_at_least(info, 18);
    let ep = base;
    let reply = base + 1;
    let granting = base + 2;
    let plain = base + 3;
    let no_reply_grant = base + 4;
    let ntfn = base + 5;
    let frame = base + 6;
    let spare = base + 7;
    let window = base + 20; // the keeper's: base + 20 .. base + 30
    let mine = base + 40; // this thread's own
    let keeper_slots = base + 60;

    make(parent, object::ENDPOINT, ep);
    make(parent, object::REPLY, reply);
    make(parent, object::NOTIFICATION, ntfn);
    make(parent, object::FRAME_4K, frame);
    make(parent, object::ENDPOINT, spare);

    let all = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;
    let write_grant = rights::WRITE | rights::GRANT;
    ok("granting cap", slot(granting).mint_from(slot(ep), all, 1));
    ok(
        "plain cap",
        slot(plain).mint_from(slot(ep), rights::WRITE, 2),
    );
    ok(
        "no grant-reply cap",
        slot(no_reply_grant).mint_from(slot(ep), write_grant, 3),
    );

    // The keeper reads its window between receives, and the kernel uses
    // the window set when the keeper blocked; an empty message makes it
    // pick up a new one.
    let set_window = |count: usize| {
        KEEP_INDEX.store(window, Ordering::Relaxed);
        KEEP_COUNT.store(count, Ordering::Relaxed);
        let _ = endpoint::send(plain, 1, &[], &[]);
        sys::yield_now();
    };

    KEEP_INDEX.store(window, Ordering::Relaxed);
    KEEP_COUNT.store(WINDOW_SLOTS, Ordering::Relaxed);
    spawn(parent, keeper_slots, addresses(0), keeper, [ep, reply, 0]);
    sys::yield_now(); // it waits in RECV

    // Two copies and a move arrive in order; the moved capability's slot
    // here is empty afterwards, and the copies work.
    let gives = [Give::copy(ntfn), Give::copy(frame), Give::moved(spare)];
    ok("send three", endpoint::send(granting, 1, &[], &gives));
    sys::yield_now();
    assert_eq!(kept(), 3, "three capabilities should have arrived");
    assert!(
        filled(window + 2),
        "the moved capability isn't in the window"
    );
    assert!(!filled(spare), "a moved capability stayed with the sender");
    ok("use a received copy", notification::signal(window));
    let polled = ok("poll", notification::poll(ntfn));
    assert_eq!(polled, Some(0), "a received copy should signal");
    clear(window);

    // Without GRANT nothing travels; the message still does.
    ok(
        "send without grant",
        endpoint::send(plain, 1, &[], &[Give::copy(ntfn)]),
    );
    sys::yield_now();
    assert_eq!(kept(), 0, "capabilities crossed without GRANT");

    // A window of one takes one; an occupied first slot takes none.
    set_window(1);
    let two = [Give::copy(ntfn), Give::copy(frame)];
    ok(
        "send to a small window",
        endpoint::send(granting, 1, &[], &two),
    );
    sys::yield_now();
    assert_eq!(kept(), 1, "a one-slot window should take one capability");

    set_window(WINDOW_SLOTS); // slot `window` is still occupied
    let one = [Give::copy(frame)];
    ok(
        "send to an occupied window",
        endpoint::send(granting, 1, &[], &one),
    );
    sys::yield_now();
    assert_eq!(kept(), 0, "transfer should stop at an occupied slot");
    clear(window);

    // Nor is there a window in a CNode the receiver may only put into.
    ok("weaken", slot(spare).copy_from(slot(CNODE), rights::WRITE));
    KEEP_CNODE.store(spare, Ordering::Relaxed);
    set_window(WINDOW_SLOTS);
    ok("send", endpoint::send(granting, 1, &[], &one));
    sys::yield_now();
    assert_eq!(kept(), 0, "capabilities went into a put-only window");
    KEEP_CNODE.store(CNODE, Ordering::Relaxed);
    set_window(WINDOW_SLOTS);
    ok("delete", slot(spare).delete());

    // A reply can carry capabilities back if the caller's capability has
    // GRANT_REPLY: the keeper moves what it received back into this
    // thread's window.
    endpoint::set_receive_window(slot(mine), 4);
    let give = [Give::copy(ntfn)];
    let call = endpoint::call(granting, RETURN_IT, &[], &give, &mut []);
    let back = ok("call with a capability", call);
    assert_eq!(
        back.info.extra_caps(),
        1,
        "the reply should carry the capability back"
    );
    assert!(
        filled(mine),
        "the returned capability isn't in this thread's window"
    );
    assert!(
        !filled(window),
        "the keeper kept the capability it moved back"
    );
    let _ = slot(mine).delete();

    // The window can be in a CNode inside another; one that names no slot
    // takes nothing.
    let (outer, inner) = (mine + 5, mine + 6);
    const RADIX: usize = 2;
    let made = try_retype(parent, object::CNODE, RADIX, outer, 2);
    ok("two CNodes", made);
    let in_node = |root: usize, index: usize| SlotRef {
        root,
        index,
        depth: RADIX,
    };
    let nest = in_node(outer, 1).copy_from(slot(inner), rights::ALL);
    ok("nest one", nest);
    let last_of_inner = SlotRef {
        root: outer,
        index: 1 << RADIX | 3,
        depth: 2 * RADIX,
    };
    let no_slot = SlotRef {
        depth: 2 * RADIX - 1,
        ..last_of_inner
    };
    for (first, arrive) in [(no_slot, 0), (last_of_inner, 1)] {
        endpoint::set_receive_window(first, 2);
        let call = endpoint::call(granting, RETURN_IT, &[], &give, &mut []);
        let back = ok("call with a nested window", call);
        assert_eq!(back.info.extra_caps(), arrive, "through a nested window");
        clear(window);
    }
    let arrived = in_node(inner, 3).identify();
    assert!(arrived.is_ok(), "it is in the inner CNode's last slot");
    endpoint::set_receive_window(slot(mine), 4);

    let call = endpoint::call(no_reply_grant, RETURN_IT, &[], &give, &mut []);
    let refused = ok("call without grant-reply", call);
    assert_eq!(
        refused.info.extra_caps(),
        0,
        "a reply carried capabilities without GRANT_REPLY"
    );
    clear(window);

    ok("revoke", slot(parent).revoke());
    println!("capability transfer, grant rights and receive windows behave");
}

/// A server recognises its own objects among the capabilities it holds,
/// whatever way they came: by badge, through copies, and only if they can
/// send. Nobody who can't receive on an endpoint learns anything about the
/// capabilities to it.
pub fn recognising(info: &BootInfo) {
    let base = info.empty.start + 160;
    let parent = untyped_at_least(info, 18);
    let ep = base;
    let other = base + 1;
    let ntfn = base + 2;
    let object = base + 3;
    let copy = base + 4;
    let mute = base + 5;
    let of_other = base + 6;
    let send_only = base + 7;
    let receive_only = base + 8;
    let empty = base + 9;

    make(parent, object::ENDPOINT, ep);
    make(parent, object::ENDPOINT, other);
    make(parent, object::NOTIFICATION, ntfn);

    let mint = |to: usize, from: usize, rights: usize, badge: u64| {
        ok("mint", slot(to).mint_from(slot(from), rights, badge));
    };
    let send = rights::WRITE | rights::GRANT;
    mint(object, ep, send, 0x1234);
    ok("copy", slot(copy).copy_from(slot(object), rights::WRITE));
    ok("mute", slot(mute).copy_from(slot(object), rights::GRANT));
    mint(of_other, other, send, 0x1234);
    ok("send only", slot(send_only).copy_from(slot(ep), send));
    let read = rights::READ;
    ok("receive", slot(receive_only).copy_from(slot(ep), read));

    // Its own, whoever derived it from what it handed out; asked with the
    // endpoint's first capability or one that may only receive.
    for asked in [ep, receive_only] {
        assert_eq!(slot(object).badge_on(asked), Ok(Some(0x1234)), "minted");
        assert_eq!(slot(copy).badge_on(asked), Ok(Some(0x1234)), "a copy");
        assert_eq!(slot(ep).badge_on(asked), Ok(Some(0)), "unbadged");
    }

    // With the rights of the capability asked about, not of the one asked with.
    let rights_of = |index: usize| {
        let sender = slot(index).sender_on(receive_only);
        sender.map(|sender| sender.map(|sender| sender.rights))
    };
    assert_eq!(rights_of(object), Ok(Some(send)), "its rights");
    assert_eq!(rights_of(copy), Ok(Some(rights::WRITE)), "a copy's, fewer");
    assert_eq!(rights_of(ep), Ok(Some(rights::ALL)), "all of them");
    assert_eq!(rights_of(of_other), Ok(None), "another endpoint's");

    // Anything else: a capability that can't send, one to another endpoint
    // with the same badge, and another type.
    for (what, index) in [
        ("can't send", mute),
        ("only receives", receive_only),
        ("another endpoint", of_other),
        ("a notification", ntfn),
    ] {
        assert_eq!(slot(index).badge_on(ep), Ok(None), "{what}");
    }

    // Only whoever may receive on the endpoint is told.
    for asker in [object, send_only, mute] {
        let refused = slot(object).badge_on(asker);
        fails("ask without READ", refused, error::ILLEGAL_OPERATION);
    }
    let not_endpoint = slot(object).badge_on(ntfn);
    fails(
        "ask about a notification",
        not_endpoint,
        error::INVALID_ARGUMENT,
    );
    let nothing = slot(empty).badge_on(ep);
    fails("an empty slot", nothing, error::FAILED_LOOKUP);

    // Its object is recognised after going through someone else too: the
    // capability a keeper on another endpoint sends back in its reply.
    let reply = base + 10;
    let window = base + 20;
    let mine = base + 40;
    make(parent, object::REPLY, reply);
    KEEP_INDEX.store(window, Ordering::Relaxed);
    KEEP_COUNT.store(1, Ordering::Relaxed);
    let keeper_arguments = [other, reply, 0];
    spawn(parent, base + 60, addresses(0), keeper, keeper_arguments);
    sys::yield_now(); // it waits in RECV

    endpoint::set_receive_window(slot(mine), 1);
    let give = [Give::moved(object)];
    let back = endpoint::call(other, RETURN_IT, &[], &give, &mut []);
    assert_eq!(ok("pass it on", back).info.extra_caps(), 1, "came back");
    assert_eq!(slot(mine).badge_on(ep), Ok(Some(0x1234)), "after a reply");

    ok("revoke", slot(parent).revoke());
    println!("a server recognises its own objects, and only its own");
}
