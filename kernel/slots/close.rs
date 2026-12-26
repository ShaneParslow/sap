//! Closing: deleting the last capability to an endpoint or notification
//! while threads still wait on it, waking one waiter per step.

use super::delete::remove;
use super::{Slot, set_cap};
use crate::cap::Cap;
use crate::preempt::{self, Preempted};
use crate::{endpoint, notification};

/// Whether threads can wait on the object `cap` names: an endpoint or a
/// notification.
pub(super) fn can_wait_on(cap: Cap) -> bool {
    matches!(cap, Cap::Endpoint { .. } | Cap::Notification { .. })
}

/// Delete the last capability to an endpoint or notification, in `slot`, a
/// step at a time (`close_step`), with a preemption point after each.
///
/// # Safety
/// `slot` must hold the last capability to an endpoint or notification, or
/// a closing capability.
pub(super) unsafe fn close(slot: *mut Slot) -> Result<(), Preempted> {
    loop {
        // SAFETY: per the caller's guarantee; until it is empty the slot
        // still holds that capability or a closing one.
        if unsafe { close_step(slot) } {
            return Ok(());
        }
        if preempt::wanted() {
            return Err(Preempted);
        }
    }
}

/// One step in deleting the last capability to an endpoint or notification,
/// in `slot`. While threads wait on the object, the capability is closing
/// and the first waiter's call is restarted: it runs again, finds the
/// capability gone and fails. Once none waits, the object is finalised and
/// the slot emptied. Returns whether the slot is empty.
///
/// The work is as long as the queue, which the deleter pays for: it drops
/// the last reference, and closing keeps anyone from making the queue
/// longer meanwhile.
///
/// # Safety
/// As for `close`.
pub(super) unsafe fn close_step(slot: *mut Slot) -> bool {
    // SAFETY: `slot` is live (caller's guarantee).
    let object = unsafe { (*slot).cap }.named();
    let (notification, ptr, still_waiting) = match object {
        Cap::Endpoint { ptr, .. } => {
            // SAFETY: the last capability names a live endpoint.
            let waiting = unsafe { endpoint::wake_first(ptr as *mut _) };
            (false, ptr, waiting)
        }

        Cap::Notification { ptr, .. } => {
            // SAFETY: the last capability names a live notification.
            let waiting = unsafe { notification::wake_first(ptr as *mut _) };
            (true, ptr, waiting)
        }

        other => panic!("cspace: closing {other:?}, which nothing waits on"),
    };

    if still_waiting {
        // SAFETY: `slot` is live; its place on the list stays.
        unsafe { set_cap(slot, Cap::Closing { notification, ptr }) };
        return false;
    }
    // SAFETY: `slot` is live and holds the object's last capability.
    unsafe { remove(slot, object, true) };
    true
}
