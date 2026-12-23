//! Timers: kernel objects that signal a notification at a set time. Made like
//! any object, by retyping untyped memory (`object::TIMER`).
//!
//! Times are what `sys::time` reads, in units of the machine's timer.

use sap_abi::args::{timer_arm, timer_set_notification};
use sap_abi::label;

use crate::sys::{Error, invoke};

/// Make `timer` signal `notification`, a capability that may signal, with its
/// badge, from now on. The timer is disarmed.
pub fn set_notification(timer: usize, notification: usize) -> Result<(), Error> {
    let mut caps = [0; 1];
    caps[timer_set_notification::NOTIFICATION_CAP] = notification;
    invoke(timer, label::TIMER_SET_NOTIFICATION, &[], &caps).map(drop)
}

/// Make `timer` signal once, when the time is `deadline`, instead of at the
/// deadline it had; at once if that has passed. Fails if it has no
/// notification, or that is gone.
pub fn arm(timer: usize, deadline: u64) -> Result<(), Error> {
    let mut words = [0; timer_arm::LENGTH];
    words[timer_arm::DEADLINE] = deadline as usize;
    invoke(timer, label::TIMER_ARM, &words, &[]).map(drop)
}

/// Make `timer` not signal until it is armed again. It may have signalled
/// already.
pub fn disarm(timer: usize) -> Result<(), Error> {
    invoke(timer, label::TIMER_DISARM, &[], &[]).map(drop)
}
