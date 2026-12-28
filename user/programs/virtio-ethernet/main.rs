//! The driver of a virtio network device, whose registers, interrupt and memory it gets from
//! the device manager. `card` talks to the device; `sap_ethernet` serves it to others.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod card;

use sap_device::Driver;
use sap_ethernet::Signals;

use card::VirtioCard;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record, and nothing ran yet.
    let driver = unsafe { Driver::start(startup_record) };

    let signals = Signals::new();
    let card = VirtioCard::start(&driver.device, signals.interrupted);
    let card = card.expect("virtio-ethernet: start the device");
    sap_ethernet::serve(card, signals, driver.endpoint)
}
