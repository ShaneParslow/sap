//! Invoking the interrupt capabilities: the control capability makes the
//! handler capability for an interrupt line, and a handler capability is what
//! a driver uses its line through. `crate::interrupt` does the work.

use sap_abi::args::{interrupt_make_handler, interrupt_set_notification};
use sap_abi::{error, label, rights};

use super::{Message, Result};
use crate::cap::Cap;
use crate::cspace;
use crate::interrupt;
use crate::slots::{self, Slot};

/// Invoke the interrupt control capability in `slot`: INTERRUPT_MAKE_HANDLER,
/// its only operation, puts the handler capability for a line in an empty
/// slot (`sap_abi::args::interrupt_make_handler`).
///
/// # Safety
/// `slot` must be the live slot holding the invoked capability.
pub unsafe fn control(slot: *mut Slot, m: &mut Message) -> Result {
    use interrupt_make_handler::{DEST_DEPTH, DEST_INDEX, LINE, ROOT_CAP};

    if m.label() != label::INTERRUPT_MAKE_HANDLER {
        return Err(error::ILLEGAL_OPERATION);
    }
    let (_, root) = m.extra_cap(ROOT_CAP)?;
    let dest = cspace::lookup_target(root, m.word(DEST_INDEX)?, m.word(DEST_DEPTH)?)?;
    // SAFETY: a lookup returns a slot of a live CNode.
    let occupied = unsafe { !(*dest).cap.is_null() };
    if occupied {
        return Err(error::DELETE_FIRST);
    }

    // SAFETY: `slot` is live and holds the control capability (this
    // function's contract); `dest` is live (looked up) and empty (checked).
    unsafe { interrupt::make_handler(slot, m.word(LINE)?, dest) }?;
    Ok(0)
}

/// Invoke the handler capability for interrupt line `line`:
/// INTERRUPT_SET_NOTIFICATION gives the notification its interrupts signal,
/// and INTERRUPT_ACKNOWLEDGE says the driver is ready for the next one.
pub fn handler(line: usize, m: &mut Message) -> Result {
    match m.label() {
        label::INTERRUPT_SET_NOTIFICATION => {
            let (source, cap) = m.extra_cap(interrupt_set_notification::NOTIFICATION_CAP)?;
            let may_signal = matches!(
                cap,
                Cap::Notification { rights, .. } if rights as usize & rights::WRITE != 0
            );
            if !may_signal {
                return Err(error::INVALID_CAPABILITY);
            }

            slots::empty_line(line)?;
            // SAFETY: `extra_cap` returns the live slot holding `cap`, which
            // emptying the line's own slot leaves alone; `cap` is a
            // notification capability that may signal (checked).
            unsafe { interrupt::set_notification(line, source, cap) };
            Ok(0)
        }

        label::INTERRUPT_ACKNOWLEDGE => {
            interrupt::acknowledge(line);
            Ok(0)
        }

        _ => Err(error::ILLEGAL_OPERATION),
    }
}
