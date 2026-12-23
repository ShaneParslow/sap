//! Invoking timers: choosing the notification a timer signals, and arming
//! and disarming it. `crate::timer` does the work.

use sap_abi::args::{timer_arm, timer_set_notification};
use sap_abi::{error, label};

use super::{Message, Result, signaller};
use crate::slots;
use crate::timer::{self, Timer};

/// Invoke a capability to `timer`: TIMER_SET_NOTIFICATION gives the
/// notification it signals, and disarms it; TIMER_ARM makes it signal at a
/// deadline, instead of the one it had; TIMER_DISARM takes that back.
///
/// # Safety
/// `timer` must be a live timer.
pub unsafe fn invoke(timer: *mut Timer, m: &mut Message) -> Result {
    match m.label() {
        label::TIMER_SET_NOTIFICATION => {
            let (source, cap) = signaller(m, timer_set_notification::NOTIFICATION_CAP)?;

            // SAFETY: `timer` is live (caller's guarantee), so its slot is.
            // `signaller` returns the live slot holding `cap`, a notification
            // capability that may signal, which emptying the timer's own slot
            // leaves alone.
            unsafe {
                timer::disarm(timer);
                slots::empty_signal_slot(timer::notification_slot(timer))?;
                timer::set_notification(timer, source, cap);
            }
            Ok(0)
        }

        label::TIMER_ARM => {
            let deadline = m.word(timer_arm::DEADLINE)?;
            // SAFETY: `timer` is live (caller's guarantee).
            unsafe { timer::arm(timer, deadline as u64) }?;
            Ok(0)
        }

        label::TIMER_DISARM => {
            // SAFETY: as above.
            unsafe { timer::disarm(timer) };
            Ok(0)
        }

        _ => Err(error::ILLEGAL_OPERATION),
    }
}
