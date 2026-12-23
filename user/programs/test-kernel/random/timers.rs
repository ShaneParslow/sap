//! Random operations on timers: giving them notifications, arming and disarming
//! them. A deadline is either past, so the timer signals during the call, or
//! so far off that it never comes: what happens must not depend on the time.

use sap_rt::abi::object;
use sap_rt::timer;

use super::pool::{Kinds, invocable};
use super::rng::Rng;

/// Deadlines from here on never come: with a clock of 1 GHz, in 292 years.
const NEVER: u64 = 1 << 63;

/// Give a timer another notification, arm it or disarm it.
pub fn change(rng: &mut Rng, kinds: &Kinds) {
    let timer = kinds.of_type(rng, object::TIMER);
    if !invocable(timer) {
        return;
    }

    let _ = match rng.below(8) {
        0..=2 => timer::set_notification(timer, kinds.of_type(rng, object::NOTIFICATION)),
        // A few deadlines, so that some are equal, and any.
        3 | 4 => timer::arm(timer, NEVER + rng.below(4) as u64),
        5 => timer::arm(timer, NEVER | rng.next()),
        6 => timer::arm(timer, rng.below(1000) as u64),
        _ => timer::disarm(timer),
    };
}
