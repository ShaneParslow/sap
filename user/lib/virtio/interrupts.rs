//! Waiting for a device to be done with something, for no longer than it may take.

use sap_rt::timer::Alarm;
use sap_rt::timers::{self, Timer};
use sap_rt::{interrupt, notification, sys};

use crate::Registers;

/// What the timer signals the notification with. An interrupt has no bit: the driver looks
/// at the device whenever it wakes.
const TIMER: u64 = 1;

/// A device's interrupts, and a timer that limits how long the wait for one is.
pub struct Interrupts {
    /// The handler of its interrupt line.
    handler: usize,
    /// What it signals.
    notification: usize,
    /// How long the device may take for one thing, in units of the clock.
    longest: u64,
    alarm: Alarm,
    _timer: Timer,
}

impl Interrupts {
    /// Have the interrupts of `handler` arrive at `notification`, which nothing else
    /// signals. The device may take `longest` for one thing, in units of the clock.
    pub fn new(handler: usize, notification: usize, longest: u64) -> Result<Self, timers::Error> {
        let timer = Timer::new(notification, TIMER)?;
        interrupt::set_notification(handler, notification)?;
        interrupt::acknowledge(handler)?;
        Ok(Interrupts {
            handler,
            notification,
            longest,
            alarm: Alarm::new(timer.number()),
            _timer: timer,
        })
    }

    /// Sleep until `is_done`, which the device of `registers` interrupts for.
    ///
    /// Panics if the device breaks, or takes too long. The driver has to end then, and be
    /// started again: the device may still write to the memory it was given, until it is
    /// reset.
    pub fn wait_until(&mut self, registers: &Registers, mut is_done: impl FnMut() -> bool) {
        let deadline = sys::time() + self.longest;
        while !is_done() {
            assert!(sys::time() < deadline, "virtio: the device doesn't answer");
            let timed = self.alarm.signal_by(deadline);
            timed.expect("virtio: a driver's timer");

            let waited = notification::wait(self.notification);
            waited.expect("virtio: wait for an interrupt");
            registers.take_interrupt();
            // What the device did up to here is seen by the check above; what it does from
            // here on interrupts again.
            let acknowledged = interrupt::acknowledge(self.handler);
            acknowledged.expect("virtio: acknowledge an interrupt");
            assert!(!registers.is_broken(), "virtio: the device is broken");
        }
    }
}
