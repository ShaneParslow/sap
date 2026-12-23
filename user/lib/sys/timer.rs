//! Timers: kernel objects that signal a notification at a set time. Made like
//! any object, by retyping untyped memory (`object::TIMER`).
//!
//! Times are what `sys::time` reads, in units of the machine's timer.

use sap_abi::args::{timer_arm, timer_set_notification};
use sap_abi::label;

use crate::sys::{Error, invoke, time};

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

/// A timer for a program that waits again and again, each time with a deadline
/// that seldom comes. If the timer is still armed with an earlier one, it stays
/// so: most waits then arm nothing, and now and then one wakes early. So
/// whoever waits looks at the time when it wakes.
#[derive(Debug)]
pub struct Alarm {
    timer: usize,
    /// The deadline it is armed with, unless that has passed.
    armed: Option<u64>,
}

impl Alarm {
    /// With the timer at `timer`, which has its notification, isn't armed, and
    /// is used by nothing else.
    pub const fn new(timer: usize) -> Self {
        Alarm { timer, armed: None }
    }

    /// Have the timer signal at `deadline` at the latest. Fails as `arm` does.
    pub fn signal_by(&mut self, deadline: u64) -> Result<(), Error> {
        let now = time();
        let is_early = |armed| now < armed && armed <= deadline;
        if self.armed.is_some_and(is_early) {
            return Ok(());
        }
        arm(self.timer, deadline)?;
        self.armed = Some(deadline);
        Ok(())
    }
}
