//! The driver of the Ethernet device in SigmaStar's SSD202D, whose registers, interrupt and
//! memory it gets from the device manager. `card` talks to the device, `registers` has what
//! those are; `sap_ethernet` serves it to others.
//!
//! The device is related to the one in Atmel's AT91RM9200. The board's firmware has set up its
//! clocks and what drives the cable, and this leaves those as they are.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod card;
mod registers;

use sap_device::Driver;
use sap_ethernet::Signals;

use card::SigmastarCard;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record, and nothing ran yet.
    let driver = unsafe { Driver::start(startup_record) };

    let signals = Signals::new();
    let timer = signals.timer();
    let timer_hz = driver.startup.timer_hz;
    let card = SigmastarCard::start(&driver.device, signals.interrupted, timer, timer_hz);
    let card = card.expect("sigmastar-ethernet: start the device");
    sap_ethernet::serve(card, signals, driver.endpoint)
}
