//! Interrupts from devices: making the handler for an interrupt line, and
//! receiving the line's interrupts as signals on a notification.

use sap_abi::args::{interrupt_make_handler, interrupt_set_notification};
use sap_abi::label;

use crate::cnode::SlotRef;
use crate::sys::{Error, invoke};

/// Put the handler capability for interrupt line `line` in the empty slot
/// `dest`, with the interrupt control capability at `control`. Fails if the
/// line has a handler.
pub fn make_handler(control: usize, line: usize, dest: SlotRef) -> Result<(), Error> {
    let mut words = [0; interrupt_make_handler::LENGTH];
    words[interrupt_make_handler::LINE] = line as u64;
    words[interrupt_make_handler::DEST_INDEX] = dest.index as u64;
    words[interrupt_make_handler::DEST_DEPTH] = dest.depth as u64;
    let caps = &[dest.root];
    invoke(control, label::INTERRUPT_MAKE_HANDLER, &words, caps).map(drop)
}

/// Make the interrupts of the line whose handler is `handler` signal
/// `notification`, a capability that may signal, with its badge. The line's
/// first interrupt can come once it is acknowledged.
pub fn set_notification(handler: usize, notification: usize) -> Result<(), Error> {
    let mut caps = [0; 1];
    caps[interrupt_set_notification::NOTIFICATION_CAP] = notification;
    invoke(handler, label::INTERRUPT_SET_NOTIFICATION, &[], &caps).map(drop)
}

/// Say that the last interrupt, if there was one, is dealt with, and that the
/// next may come. Until then the line raises no other. Look at the device once
/// more afterwards: what it did in between may not interrupt again.
pub fn acknowledge(handler: usize) -> Result<(), Error> {
    invoke(handler, label::INTERRUPT_ACKNOWLEDGE, &[], &[]).map(drop)
}
