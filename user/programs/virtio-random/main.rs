//! The driver of a virtio entropy device: serves the random bytes of one device, whose
//! registers, interrupt and memory it gets from the device manager, as `Random`
//! (`interfaces/system/random.capnp`). `source` talks to the device; this file is the
//! server around it.
//!
//! It does one call at a time, and waits for the device meanwhile. When the device breaks,
//! so does this program: its supervisor starts it again, which resets the device.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod source;

use sap_device::Driver;
use sap_interfaces::random_capnp::random as methods;
use sap_interfaces::rpc::random;
use sap_process::process_slot;
use sap_rpc::{Exception, Gives, Listener, NoChannels, RETURN_WORDS, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;

use source::Source;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record, and nothing ran yet.
    let driver = unsafe { Driver::start(startup_record) };

    let notification = Pool::new(object::NOTIFICATION).take();
    let source = Source::start(
        &driver.device,
        notification.expect("virtio-random: a notification"),
        driver.startup.timer_hz,
    );
    let source = source.expect("virtio-random: start the device");

    let reply = Pool::new(object::REPLY).take();
    let listener = Listener {
        endpoint: driver.endpoint,
        reply: reply.expect("virtio-random: a reply object"),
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
    panic!("virtio-random: receive: {error:?}");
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
