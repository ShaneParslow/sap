//! The runtime's timers (`sap_rt::timers`), and the alarm that waits again and
//! again with one (`sap_rt::timer::Alarm`). The kernel's own tests are about the
//! timer itself.

use sap_rt::abi::{object, rights};
use sap_rt::slots::{OwnedSlot, slot};
use sap_rt::timer::Alarm;
use sap_rt::timers::Timer;
use sap_rt::{account, notification, println, slots, sys, untyped};

use crate::{Env, untyped_at_least};

/// The badge the timer signals with.
const BADGE: usize = 0b100;

pub fn check_timers(info: &Env) {
    let used = || (account::usage(info.account), slots::in_use());
    let region = untyped_at_least(info, 16);
    let event = OwnedSlot::empty().expect("a slot");
    let made = untyped::retype(region, object::NOTIFICATION, 0, slot(event.number()), 1);
    made.expect("a notification");

    // One can't be made to signal what the program may only wait for, and nothing
    // is left of the attempt.
    let before = used();
    let deaf = OwnedSlot::empty().expect("a slot");
    let copied = slot(deaf.number()).copy_from(slot(event.number()), rights::READ);
    copied.expect("a copy to wait on");
    assert!(Timer::new(deaf.number(), BADGE).is_err());
    drop(deaf);
    assert_eq!(used(), before, "after a timer that couldn't be made");

    let timer = Timer::new(event.number(), BADGE).expect("a timer");
    check_alarm(info, &timer, event.number());

    // It ends when it is dropped, armed as it is.
    let millisecond = info.timer_hz / 1000;
    let armed = sap_rt::timer::arm(timer.number(), sys::time() + 20 * millisecond);
    armed.expect("arm");
    drop(timer);
    assert_eq!(used(), before, "after a timer that was dropped");
    let start = sys::time();
    while sys::time() - start < 30 * millisecond {
        sys::yield_now();
    }
    assert_eq!(notification::poll(event.number()), Ok(None), "it is gone");

    println!("a timer ends with the program's use of it, and an alarm is never late");
}

/// An alarm signals by each deadline it is given, whatever it was given before.
fn check_alarm(info: &Env, timer: &Timer, event: usize) {
    let second = info.timer_hz;
    let mut alarm = Alarm::new(timer.number());
    let mut signal_by = |deadline| alarm.signal_by(deadline).expect("the alarm");

    // Sooner than the last one, which hasn't come.
    signal_by(sys::time() + 1000 * second);
    let start = sys::time();
    let deadline = start + second / 100;
    signal_by(deadline);
    assert_eq!(notification::wait(event), Ok(BADGE));
    let woke = sys::time();
    assert!(woke >= deadline && woke < start + second, "a sooner one");

    // Later than the last one, which has come.
    let deadline = sys::time() + second / 100;
    signal_by(deadline);
    assert_eq!(notification::wait(event), Ok(BADGE));
    assert!(sys::time() >= deadline, "after one that has passed");

    // Later than the last one, which hasn't: it may signal by that one already.
    let first = sys::time() + second / 100;
    let deadline = first + second / 100;
    signal_by(first);
    signal_by(deadline);
    while sys::time() < deadline {
        signal_by(deadline);
        assert_eq!(notification::wait(event), Ok(BADGE));
        assert!(sys::time() >= first, "woken by nothing");
    }
}
