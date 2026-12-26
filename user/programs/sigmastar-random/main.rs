//! The driver of the random number generator in SigmaStar's SSD202D: serves its bytes, whose
//! registers it gets as an argument, as `Random` (`interfaces/system/random.capnp`).
//! `source` talks to the device; this file is the server around it.
//!
//! It does one call at a time, and waits for the device meanwhile. When the device breaks,
//! so does this program, and its supervisor starts it again.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod source;

/// Generated from the component schema of `sigmastar-random`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod sigmastar_random_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/sigmastar-random/sigmastar_random_capnp.rs"
        ));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::sigmastar_random_capnp::sigmastar_random_bootstrap;
use sap_interfaces::random_capnp::random as methods;
use sap_interfaces::rpc::random;
use sap_process::process_slot;
use sap_rpc::{Exception, Gives, Listener, NoChannels, RETURN_WORDS, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{object, rights};
use sap_rt::objects::Pool;
use sap_rt::runtime::{self, Resources};
use sap_rt::{mapping, print, startup};

use source::Source;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<sigmastar_random_bootstrap::Reader>()
        .expect("sigmastar-random: bootstrap message");
    let import = |index| startup::import(startup, index).expect("sigmastar-random: no such import");
    print::set_log(import(bootstrap.get_log()));

    let page = import(bootstrap.get_registers());
    let page = mapping::map_for_good(&[page], rights::READ | rights::WRITE);
    let page = page.expect("sigmastar-random: map its registers");
    let registers = page + bootstrap.get_registers_offset() as usize;
    // SAFETY: the page is mapped for good, and the device manager found such a device's
    // registers at that offset.
    let source = unsafe { Source::start(registers, startup.timer_hz) };

    let reply = Pool::new(object::REPLY).take();
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: reply.expect("sigmastar-random: a reply object"),
        space: process_slot::CNODE,
        // It has no objects to give, and no call brings any.
        outgoing: 0,
        window: Window::NONE,
    };
    let mut service = Service { source };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut NoChannels, &mut answer, |request, answer| {
        random::serve(&mut service, request, answer)
    });
    panic!("sigmastar-random: receive: {error:?}");
}

/// The device, as every client has it.
struct Service {
    source: Source,
}

impl random::Server for Service {
    fn bytes(
        &mut self,
        request: &Request,
        params: methods::bytes_params::Reader,
        results: methods::bytes_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let count = params.get_count();
        // The answer's own words, the results' pointer, and the bytes.
        if RETURN_WORDS + 1 + (count as usize).div_ceil(8) > request.room {
            return Err(Exception::failed("more than the answer has room for"));
        }
        self.source.fill(results.init_data(count));
        Ok(())
    }
}
