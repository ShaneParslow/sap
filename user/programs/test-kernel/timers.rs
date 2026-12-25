//! Timers: that one signals at its deadline, once and not before; that many
//! signal in the order they are due; and what taking capabilities away does.

use core::ops::Range;

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, object, rights};
use sap_rt::{notification, println, sys, tcb, timer};

use crate::support::{
    AUDIT, addresses, fails, make, make_many, ok, slot, spawn, try_retype, untyped_at_least,
};

/// Longer than any test here lasts, in seconds.
const LATER: u64 = 3600;

/// One timer: its deadline, before and after it has passed, set again and
/// taken back; and refusals.
pub fn deadlines(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 8;
    let own = base;
    let badged = base + 1;
    let read_only = base + 2;
    let clock = base + 3;
    let second = info.timer_hz;

    make(parent, object::NOTIFICATION, own);
    let badge = slot(badged).mint_from(slot(own), rights::WRITE, 0b100);
    ok("badge", badge);
    let copy = slot(read_only).copy_from(slot(own), rights::READ);
    ok("a capability that can't signal", copy);
    make(parent, object::TIMER, clock);
    let made = ok("identify", slot(clock).identify()).object_type;
    assert_eq!(made, object::TIMER, "a timer says so");

    // It needs a notification, which it may signal.
    let arm = timer::arm(clock, sys::time());
    fails("arm without one", arm, error::INVALID_CAPABILITY);
    ok("disarm what isn't armed", timer::disarm(clock));
    let refused = timer::set_notification(clock, read_only);
    fails("one it can't signal", refused, error::INVALID_CAPABILITY);
    let refused = timer::set_notification(clock, clock);
    fails("a timer for one", refused, error::INVALID_CAPABILITY);
    ok("set it", timer::set_notification(clock, badged));

    // It signals once, not before its deadline, and soon after. A tick of the
    // scheduler, 10 ms, would be too late: a timer interrupts by itself. The
    // best of a few, since the machine under an emulator can be held up.
    let mut best = u64::MAX;
    for _ in 0..20 {
        let deadline = sys::time() + second / 500;
        ok("arm", timer::arm(clock, deadline));
        let bits = ok("sleep", notification::wait(own));
        let now = sys::time();
        assert_eq!(bits, 0b100, "the timer signals with its badge");
        assert!(now >= deadline, "it signalled {} early", deadline - now);
        best = best.min(now - deadline);
    }
    let allowed = if AUDIT { second / 100 } else { second / 1000 };
    assert!(best < allowed, "the best was {best} late");
    assert!(!signals_within(own, second / 50), "it signalled again");

    // A deadline in the past signals at once.
    for deadline in [0, 1, sys::time()] {
        ok("arm", timer::arm(clock, deadline));
        let bits = ok("poll", notification::poll(own));
        assert_eq!(bits, Some(0b100), "a deadline that has passed");
    }

    // Another deadline replaces the first, whether earlier or later.
    ok("arm", timer::arm(clock, sys::time() + LATER * second));
    ok("arm sooner", timer::arm(clock, sys::time() + second / 500));
    assert!(signals_within(own, second), "the earlier deadline");
    ok("arm", timer::arm(clock, sys::time() + soon(info)));
    ok("arm later", timer::arm(clock, u64::MAX));
    assert!(!signals_within(own, after(info)), "the deadline it had");

    // Disarmed, by itself or with a new notification, it doesn't signal.
    ok("arm", timer::arm(clock, sys::time() + soon(info)));
    ok("disarm", timer::disarm(clock));
    assert!(!signals_within(own, after(info)), "a disarmed timer");
    ok("arm", timer::arm(clock, sys::time() + soon(info)));
    ok("set another", timer::set_notification(clock, own));
    assert!(!signals_within(own, after(info)), "it was disarmed");
    ok("arm", timer::arm(clock, 0));
    let bits = ok("poll", notification::poll(own));
    assert_eq!(bits, Some(0), "the other one has no badge");

    ok("revoke", slot(parent).revoke());
    println!(
        "timers signal at their deadlines, {} us late at best",
        micros(info, best)
    );
}

/// What happens to an armed timer when capabilities go: to its notification,
/// to it, and to the memory it is in.
pub fn revocation(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 8;
    let own = base;
    let badged = base + 1;
    let clock = base + 2;
    let copy = base + 3;
    let memory = base + 4;
    let soon = soon(info);

    make(parent, object::NOTIFICATION, own);
    let carved = try_retype(parent, object::UNTYPED, 12, memory, 1);
    ok("memory for the timer", carved);

    // Revoking the badge the kernel got revokes its copy.
    make(memory, object::TIMER, clock);
    let badge = slot(badged).mint_from(slot(own), rights::WRITE, 0b100);
    ok("badge", badge);
    ok("set it", timer::set_notification(clock, badged));
    ok("arm", timer::arm(clock, sys::time() + soon));
    ok("revoke the badge", slot(badged).revoke());
    assert!(!signals_within(own, after(info)), "a revoked capability");
    let arm = timer::arm(clock, 0);
    fails("arm it now", arm, error::INVALID_CAPABILITY);

    // It stays armed while there is a capability to it, and no longer.
    ok("set it", timer::set_notification(clock, badged));
    ok("copy", slot(copy).copy_from(slot(clock), rights::ALL));
    ok("arm", timer::arm(clock, sys::time() + soon));
    ok("delete one", slot(clock).delete());
    let signals = signals_within(own, soon + info.timer_hz);
    assert!(signals, "through the other");
    ok("arm", timer::arm(copy, sys::time() + soon));
    ok("delete the other", slot(copy).delete());
    assert!(!signals_within(own, after(info)), "a deleted timer");

    // Its memory goes, and is used again.
    for _ in 0..2 {
        ok("revoke its memory", slot(memory).revoke());
        make_many(memory, object::TIMER, clock, 2);
        for one in [clock, clock + 1] {
            ok("set it", timer::set_notification(one, own));
            ok("arm", timer::arm(one, sys::time() + soon));
        }
    }
    ok("revoke its memory", slot(memory).revoke());
    make(memory, object::FRAME_4K, clock);
    assert!(!signals_within(own, after(info)), "timers that are gone");

    ok("revoke", slot(parent).revoke());
    println!("timers end with their notification, and with themselves");
}

/// Many timers at once, with deadlines apart, close together and equal, some
/// set twice or taken back: each signals once, in the order they are due.
pub fn many(info: &BootInfo) {
    /// Each signals a bit of its own, so 64 share a notification.
    const TIMERS: usize = 256;
    const PER_NOTIFICATION: usize = 64;
    const NOTIFICATIONS: usize = TIMERS / PER_NOTIFICATION;

    let parent = untyped_at_least(info, 17);
    let base = info.empty.start + 8;
    let notifications = base;
    let badged = base + NOTIFICATIONS;
    let timers = badged + 1;

    make_many(parent, object::NOTIFICATION, notifications, NOTIFICATIONS);
    make_many(parent, object::TIMER, timers, TIMERS);
    for i in 0..TIMERS {
        let own = notifications + i / PER_NOTIFICATION;
        let bit = 1 << (i % PER_NOTIFICATION);
        let badge = slot(badged).mint_from(slot(own), rights::WRITE, bit);
        ok("badge", badge);
        ok("set it", timer::set_notification(timers + i, badged));
        // The timer keeps a copy.
        ok("delete the badge", slot(badged).delete());
    }

    // Every fifth is armed twice, and every seventh taken back.
    let all = timers..timers + TIMERS;
    let signalling = notifications..notifications + NOTIFICATIONS;
    let (start, (deadlines, took)) = arm_in_time(info, all, signalling, |start| {
        let mut deadlines = spread::<TIMERS>(info, start).map(Some);
        let arming = sys::time();
        for (i, deadline) in deadlines.iter().enumerate() {
            let first = if i % 5 == 0 {
                u64::MAX
            } else {
                deadline.unwrap()
            };
            ok("arm", timer::arm(timers + i, first));
        }
        let took = sys::time() - arming;

        for (i, deadline) in deadlines.iter_mut().enumerate() {
            if i % 5 == 0 {
                ok("arm again", timer::arm(timers + i, deadline.unwrap()));
            }
            if i % 7 == 0 {
                ok("disarm", timer::disarm(timers + i));
                *deadline = None;
            }
        }
        (deadlines, took)
    });

    // Watch them signal, and for a while whether one does that shouldn't. The emulator may
    // not have run for most of that while, so those still missing get longer.
    let mut signalled = [false; TIMERS];
    let end = start + info.timer_hz / 10;
    let is_missing = |signalled: &[bool; TIMERS]| {
        let mut all = deadlines.iter().zip(signalled);
        all.any(|(deadline, &signalled)| deadline.is_some() && !signalled)
    };
    while sys::time() < end || (is_missing(&signalled) && sys::time() < end + info.timer_hz) {
        for n in 0..NOTIFICATIONS {
            let bits = ok("poll", notification::poll(notifications + n)).unwrap_or(0);
            let now = sys::time();
            for bit in (0..PER_NOTIFICATION).filter(|bit| bits & (1 << bit) != 0) {
                let i = n * PER_NOTIFICATION + bit;
                assert!(!signalled[i], "timer {i} signalled twice");
                let due = deadlines[i].unwrap_or_else(|| panic!("timer {i} was disarmed"));
                assert!(due <= now, "timer {i} signalled early");
                signalled[i] = true;
            }
        }
    }
    for (i, deadline) in deadlines.iter().enumerate() {
        assert_eq!(
            signalled[i],
            deadline.is_some(),
            "whether timer {i} signalled"
        );
    }

    in_order(info, timers, notifications);
    let each = micros(info, took * 10 / TIMERS as u64);
    ok("revoke", slot(parent).revoke());
    println!(
        "{TIMERS} timers signal once each, in order; arming one takes {}.{} us",
        each / 10,
        each % 10
    );
}

/// Deadlines spread over 40 ms from `start`: groups of 16 are equal, others a unit
/// apart.
fn spread<const TIMERS: usize>(info: &BootInfo, start: u64) -> [u64; TIMERS] {
    let millisecond = info.timer_hz / 1000;
    let mut random: u64 = 0x5a9;
    core::array::from_fn(|i| {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        match i % 4 {
            0 => start + (i as u64 / 64) * 10 * millisecond,
            1 => start + 5 * millisecond + i as u64,
            _ => start + (random >> 33) % (40 * millisecond),
        }
    })
}

/// Take turns with another thread of the same priority while timers keep
/// signalling: a turn is as long as without them, not cut short by each.
pub fn turns(info: &BootInfo) {
    const TIMERS: usize = 200;
    let parent = untyped_at_least(info, 18);
    let base = info.empty.start + 8;
    let own = base;
    let thread = base + 1;
    let timers = base + 8;

    make(parent, object::NOTIFICATION, own);
    make_many(parent, object::TIMER, timers, TIMERS);
    for one in timers..timers + TIMERS {
        ok("set it", timer::set_notification(one, own));
    }

    // Through its turn, which is five ticks, and this thread's next.
    let every = info.timer_hz / 2000;
    for (i, one) in (timers..timers + TIMERS).enumerate() {
        let deadline = sys::time() + (i as u64 + 1) * every;
        ok("arm", timer::arm(one, deadline));
    }
    spawn(parent, thread, addresses(0), spinner, [0; 3]);
    let before = sys::time();
    sys::yield_now();
    let turn = sys::time() - before;
    ok("stop it", tcb::suspend(thread));

    let least = info.timer_hz / 25;
    assert!(turn > least, "its turn was {} us", micros(info, turn));
    ok("revoke", slot(parent).revoke());
    println!(
        "a turn is {} us, whoever's timers signal",
        micros(info, turn)
    );
}

extern "C" fn spinner(_: usize, _: usize, _: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Arm the 64 timers from `timers` on, which each signal a bit of `own`, at
/// deadlines in an order of their own, and check that the bits come in it.
fn in_order(info: &BootInfo, timers: usize, own: usize) {
    const COUNT: usize = 64;
    let gap = info.timer_hz / 20_000;
    // Each number below 64 once: 37 has no divisor in common with it.
    let place = |i: usize| i * 37 % COUNT;
    arm_in_time(info, timers..timers + COUNT, own..own + 1, |start| {
        for i in 0..COUNT {
            let deadline = start + place(i) as u64 * gap;
            ok("arm", timer::arm(timers + i, deadline));
        }
    });

    let mut arrived = 0;
    while arrived < COUNT {
        let bits = ok("wait", notification::wait(own));
        let count = bits.count_ones() as usize;
        for i in (0..COUNT).filter(|i| bits & (1 << i) != 0) {
            let expected = arrived..arrived + count;
            assert!(
                expected.contains(&place(i)),
                "timer {i} is number {}, but signalled among {expected:?}",
                place(i)
            );
        }
        arrived += count;
    }
}

/// Have `arm` arm `timers`, with deadlines from the time it gets on, and return
/// that time and what `arm` did. If arming them took until then, which it can on a
/// busy machine under the emulator, start again with a later one: disarm them, and
/// forget what they signalled to `notifications`.
fn arm_in_time<T>(
    info: &BootInfo,
    timers: Range<usize>,
    notifications: Range<usize>,
    mut arm: impl FnMut(u64) -> T,
) -> (u64, T) {
    for times in [1, 4, 16, 64] {
        let start = sys::time() + times * time_to_arm(info);
        let armed = arm(start);
        if sys::time() < start {
            return (start, armed);
        }

        for timer in timers.clone() {
            ok("disarm", timer::disarm(timer));
        }
        for notification in notifications.clone() {
            ok("forget", notification::poll(notification));
        }
    }
    panic!("arming takes too long");
}

/// Longer than arming the timers of a test normally takes: the audit, if it runs,
/// looks at every timer after each call.
fn time_to_arm(info: &BootInfo) -> u64 {
    if AUDIT {
        2 * info.timer_hz
    } else {
        info.timer_hz / 10
    }
}

/// How long after now a deadline is that must not have passed yet a few calls
/// later, however slow the machine under the emulator is at the moment.
fn soon(info: &BootInfo) -> u64 {
    time_to_arm(info) / 2
}

/// Longer than `soon`, by enough to see whether a timer signals.
fn after(info: &BootInfo) -> u64 {
    time_to_arm(info) * 3 / 4
}

/// Whether `ntfn` is signalled within `time`.
fn signals_within(ntfn: usize, time: u64) -> bool {
    let end = sys::time() + time;
    while sys::time() < end {
        if ok("poll", notification::poll(ntfn)).is_some() {
            return true;
        }
        sys::yield_now();
    }
    false
}

/// `time` in microseconds.
fn micros(info: &BootInfo, time: u64) -> u64 {
    time * 1_000_000 / info.timer_hz
}
