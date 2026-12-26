//! The driver of a virtio network device, whose registers, interrupt and memory it gets as
//! arguments. `card` talks to the device; `sap_ethernet` serves it to others.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod card;

/// Generated from the component schema of `virtio-ethernet`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod virtio_ethernet_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-ethernet/virtio_ethernet_capnp.rs"
        ));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::virtio_ethernet_capnp::virtio_ethernet_bootstrap;
use sap_ethernet::Signals;
use sap_rt::runtime::{self, Resources};
use sap_rt::{print, startup};

use card::{Parts, VirtioCard};

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<virtio_ethernet_bootstrap::Reader>()
        .expect("virtio-ethernet: bootstrap message");
    let import = |index| startup::import(startup, index).expect("virtio-ethernet: no such import");
    print::set_log(import(bootstrap.get_log()));

    let signals = Signals::new();
    let card = VirtioCard::start(Parts {
        registers: import(bootstrap.get_registers()),
        registers_offset: bootstrap.get_registers_offset() as usize,
        interrupt: import(bootstrap.get_interrupt()),
        signal: signals.interrupted,
        queues: import(bootstrap.get_queues()),
        received: [
            import(bootstrap.get_received0()),
            import(bootstrap.get_received1()),
            import(bootstrap.get_received2()),
            import(bootstrap.get_received3()),
        ],
        sent: [import(bootstrap.get_sent0()), import(bootstrap.get_sent1())],
    });
    let card = card.expect("virtio-ethernet: start the device");
    sap_ethernet::serve(card, signals, import(bootstrap.get_endpoint()))
}
