//! The driver of the Ethernet device in SigmaStar's SSD202D, whose registers, interrupt and
//! memory it gets as arguments. `card` talks to the device, `registers` has what those are;
//! `sap_ethernet` serves it to others.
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

/// Generated from the component schema of `sigmastar-ethernet`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod sigmastar_ethernet_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/sigmastar-ethernet/sigmastar_ethernet_capnp.rs"
        ));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::sigmastar_ethernet_capnp::sigmastar_ethernet_bootstrap;
use sap_ethernet::Signals;
use sap_rt::runtime::{self, Resources};
use sap_rt::{print, startup};

use card::{Parts, SigmastarCard};

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<sigmastar_ethernet_bootstrap::Reader>()
        .expect("sigmastar-ethernet: bootstrap message");
    let import = |index| {
        let import = startup::import(startup, index);
        import.expect("sigmastar-ethernet: no such import")
    };
    print::set_log(import(bootstrap.get_log()));

    let signals = Signals::new();
    let address = bootstrap.get_address();
    let card = SigmastarCard::start(Parts {
        setup: import(bootstrap.get_setup()),
        setup_offset: bootstrap.get_setup_offset() as usize,
        registers: import(bootstrap.get_registers()),
        registers_offset: bootstrap.get_registers_offset() as usize,
        interrupt: import(bootstrap.get_interrupt()),
        signal: signals.interrupted,
        timer: signals.timer(),
        timer_hz: startup.timer_hz,
        ring: import(bootstrap.get_ring()),
        received: [
            import(bootstrap.get_received0()),
            import(bootstrap.get_received1()),
            import(bootstrap.get_received2()),
            import(bootstrap.get_received3()),
        ],
        sent: [import(bootstrap.get_sent0()), import(bootstrap.get_sent1())],
        dma_offset: bootstrap.get_dma_offset(),
        // One of another length is as none.
        address: address.ok().and_then(|address| address.try_into().ok()),
    });
    let card = card.expect("sigmastar-ethernet: start the device");
    sap_ethernet::serve(card, signals, import(bootstrap.get_endpoint()))
}
