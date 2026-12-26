//! Interrupts from devices, delivered to user mode, as in seL4: a driver
//! hears of its device's interrupts as signals on a notification.
//!
//! Devices raise *interrupt lines*, numbered by the machine's interrupt
//! controller (`crate::arch::interrupts`). A line is used through a handler
//! capability (`Cap::InterruptHandler`), which the holder of the control
//! capability (`Cap::InterruptControl`, the root task's at boot) makes, at
//! most one per line at a time, not counting copies of it. Through it, the
//! driver gives the line the notification to signal and acknowledges
//! interrupts (`crate::invocation::interrupt`).
//!
//! A line interrupts only when the driver is ready for it:
//!
//! - *off* until the driver first acknowledges it;
//! - *on* after that. An interrupt signals the notification, with the badge
//!   of the capability the driver gave, and the line is then
//! - *in service*: it can't interrupt again until the driver acknowledges
//!   it, which it does once it has dealt with the device. So a driver that
//!   does nothing gets one interrupt, not an endless stream of them.
//!
//! The kernel holds the notification's capability in a slot of its own, on
//! the derivation tree like any other: revoking it, or the memory the
//! notification is in, empties the slot, and the line goes off at its next
//! interrupt.

use core::ptr;

use sap_abi::{error, rights};

use crate::arch::interrupts as controller;
use crate::cap::Cap;
use crate::global::Global;
use crate::mm::{BootAllocator, PAGE_SIZE};
use crate::notification;
use crate::slots::{self, Slot};

/// What the kernel knows about one line. All zero, as at boot, it is off.
#[repr(C)]
struct Line {
    /// The capability to the notification its interrupts signal, or empty.
    notification: Slot,
    /// Whether there is a handler capability for it.
    has_handler: bool,
    /// Whether it interrupted and wasn't acknowledged since. The controller
    /// then holds further interrupts back.
    in_service: bool,
}

/// The lines, by number: the first of `count`, in memory of their own.
struct Lines {
    first: *mut Line,
    count: usize,
}

static LINES: Global<Lines> = Global::new(Lines {
    first: ptr::null_mut(),
    count: 0,
});

/// Take the memory for the controller's lines from the boot allocator. Call
/// once, before the root task starts.
pub fn init(alloc: &mut BootAllocator) {
    let count = controller::line_count();
    if count == 0 {
        crate::warn!("interrupt: no interrupt controller, so drivers get no interrupts");
        return;
    }

    let bytes = count * size_of::<Line>();
    let pa = alloc.alloc_contiguous(bytes.div_ceil(PAGE_SIZE));
    let first = crate::arch::phys_to_virt(pa) as *mut Line;
    // SAFETY: memory just allocated, large enough, which nothing else refers
    // to; a zeroed line is off, with an empty slot.
    unsafe { ptr::write_bytes(first, 0, count) };

    // SAFETY: at boot, nothing else uses the lines.
    *unsafe { LINES.get() } = Lines { first, count };
    crate::info!("interrupt: {count} lines");
}

/// The line numbered `number`, if the controller has it. It is live for good.
fn line(number: usize) -> Option<*mut Line> {
    // SAFETY: two fields read, set once at boot; the reference ends here.
    let (first, count) = unsafe {
        let lines = LINES.get();
        (lines.first, lines.count)
    };
    let exists = (controller::FIRST_LINE..count).contains(&number);
    exists.then(|| first.wrapping_add(number))
}

/// The line that a handler capability, or the controller, names.
fn existing(number: usize) -> *mut Line {
    line(number).unwrap_or_else(|| panic!("interrupt: no line {number}"))
}

/// The kernel's slot for the notification line `number` signals.
pub fn notification_slot(number: usize) -> *mut Slot {
    // SAFETY: lines are live for good; this only takes a field's address.
    unsafe { &raw mut (*existing(number)).notification }
}

/// Take an interrupt: signal the notification of the line that raised it.
/// Another line's still waiting interrupts again.
pub fn on_interrupt() {
    let Some(number) = controller::claim() else {
        // Another reason is gone by now.
        return;
    };

    let line = existing(number);
    // SAFETY: a live line; its slot's capability, copied out.
    let cap = unsafe { slots::cap_in(&raw const (*line).notification) };
    let Cap::Notification { ptr, badge, .. } = cap else {
        // Its notification is gone, so nobody would acknowledge it.
        controller::complete(number);
        controller::disable(number);
        return;
    };

    // SAFETY: a live line; one field.
    unsafe { (*line).in_service = true };
    // SAFETY: a notification capability names a live notification.
    unsafe { notification::signal(ptr as *mut _, badge) };
}

/// Make the handler capability for line `number`, a child of the control
/// capability in `control`, in the empty slot `dest`. Fails, with an error
/// code, if there is no such line, or it has a handler.
///
/// # Safety
/// Both must be live slots; `control` holding a control capability, `dest`
/// empty.
pub unsafe fn make_handler(
    control: *mut Slot,
    number: usize,
    dest: *mut Slot,
) -> Result<(), usize> {
    let line = line(number).ok_or(error::RANGE_ERROR)?;
    // SAFETY: a live line; one field.
    if unsafe { (*line).has_handler } {
        return Err(error::REVOKE_FIRST);
    }

    // SAFETY: as above.
    unsafe { (*line).has_handler = true };
    let cap = Cap::InterruptHandler { line: number };
    // SAFETY: both are live slots, `dest` empty (caller's guarantee).
    unsafe { slots::insert_original(cap, Some(control), dest) };
    Ok(())
}

/// Make the interrupts of line `number` signal the notification whose
/// capability, `cap`, is in `source`, from now on; its slot must have been
/// emptied (`slots::empty_signal_slot`).
///
/// # Safety
/// `source` must be a live slot holding `cap`, a notification capability that
/// may signal.
pub unsafe fn set_notification(number: usize, source: *mut Slot, cap: Cap) {
    // SAFETY: `source` is a live slot holding `cap`, and the line's slot is a
    // live, empty slot (caller's guarantee).
    unsafe { slots::insert_derived(cap.masked(rights::WRITE), source, notification_slot(number)) };
}

/// The driver has dealt with line `number`'s last interrupt, if there was
/// one, and is ready for the next. Without a notification, the line stays as
/// it is.
pub fn acknowledge(number: usize) {
    let line = existing(number);
    // SAFETY: a live line; its slot's capability, copied out.
    let cap = unsafe { slots::cap_in(&raw const (*line).notification) };
    if cap.is_null() {
        return;
    }

    controller::enable(number);
    // SAFETY: as above; one field.
    if unsafe { (*line).in_service } {
        // SAFETY: as above, for one write.
        unsafe { (*line).in_service = false };
        controller::complete(number);
    }
}

/// Line `number`'s last handler capability is gone, and its slot is empty:
/// it goes off, and can be given a new handler.
pub fn release(number: usize) {
    let line = existing(number);
    // SAFETY: a live line; one field.
    if unsafe { (*line).in_service } {
        controller::complete(number);
    }
    controller::disable(number);

    // SAFETY: as above; two fields.
    unsafe {
        (*line).in_service = false;
        (*line).has_handler = false;
    }
}

#[cfg(feature = "audit")]
pub mod audit {
    //! What the audit (`crate::audit`) needs to know about the lines.

    use core::ops::Range;

    use super::{LINES, Line, Slot, controller, line, notification_slot, slots};

    /// The numbers of the lines that devices can have.
    pub fn numbers() -> Range<usize> {
        controller::FIRST_LINE..count()
    }

    /// How many lines there is memory for, from number 0 on.
    fn count() -> usize {
        // SAFETY: one field read, set once at boot; the reference ends here.
        unsafe { LINES.get() }.count
    }

    /// Whether `slot` is one of the lines' slots.
    pub fn is_slot(slot: *const Slot) -> bool {
        // SAFETY: as in `count`.
        let first = unsafe { LINES.get() }.first;
        let offset = slot.addr().wrapping_sub(first.addr());
        offset / size_of::<Line>() < count() && offset % size_of::<Line>() == 0
    }

    /// The slot of line `number`, which exists, after checking the line: one
    /// without a handler has no notification and isn't in service.
    pub fn checked_slot(number: usize) -> *mut Slot {
        let at = line(number).expect("audit: a line that exists");
        // SAFETY: a live line; its slot's capability, copied out.
        let cap = unsafe { slots::cap_in(&raw const (*at).notification) };
        // SAFETY: as above; two fields, read by value.
        let (has_handler, in_service) = unsafe { ((*at).has_handler, (*at).in_service) };
        assert!(
            has_handler || cap.is_null() && !in_service,
            "audit: interrupt line {number} is in use without a handler"
        );
        notification_slot(number)
    }

    /// Whether line `number` has a handler.
    pub fn has_handler(number: usize) -> bool {
        // SAFETY: a live line; one field.
        line(number).is_some_and(|line| unsafe { (*line).has_handler })
    }
}

const _: () = assert!(core::mem::offset_of!(Line, notification) == 0);
