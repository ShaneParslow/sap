//! Gives all programs random bytes (`interfaces/system/random.capnp`), any number of them,
//! made from a few of the machine's random device (`sap_random`). So they get them at the
//! speed of the processor, and don't depend on a device alone for what they were given
//! before.
//!
//! On a machine without a random device every call fails.
//! TODO: the D1's device, which is part of its crypto engine.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `random`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod random_capnp {
        include!(concat!(env!("OUT_DIR"), "/random/random_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::random_capnp::random_bootstrap;
use sap_interfaces::random_capnp::random as methods;
use sap_interfaces::rpc::{devices, random};
use sap_process::process_slot;
use sap_random::Generator;
use sap_rpc::{
    Error, Exception, Gives, Listener, NoChannels, Object, RETURN_WORDS, Request, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::OwnedSlot;
use sap_rt::{print, println, startup, sys};

/// After how many seconds the next call has something new from the device mixed in.
const MIX_AFTER: u64 = 60;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<random_bootstrap::Reader>()
        .expect("random: bootstrap message");
    let import = |index| startup::import(startup, index).expect("random: no such import");
    print::set_log(import(bootstrap.get_log()));

    let source = source(import(bootstrap.get_devices())).expect("random: ask for the device");
    if source.is_none() {
        println!("this machine has no random device");
    }
    let mix_after = MIX_AFTER * startup.timer_hz;
    let mut service = Service {
        supply: source.map(|source| Supply::new(source, mix_after)),
    };

    let reply = Pool::new(object::REPLY).take();
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: reply.expect("random: a reply object"),
        space: process_slot::CNODE,
        // It has no objects to give, and no call brings any.
        outgoing: 0,
        window: Window::NONE,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut NoChannels, &mut answer, |request, answer| {
        random::serve(&mut service, request, answer)
    });
    panic!("random: receive: {error:?}");
}

/// The first random device of the device manager at `devices`, if there is any.
fn source(devices: usize) -> Result<Option<OwnedSlot>, Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let count = devices::Client(Object::new(devices)).random_devices(&mut words, |_, _| ())?;
    if count.get()?.get_count() == 0 {
        return Ok(None);
    }

    let arrives = OwnedSlot::empty().expect("random: a slot");
    let mut devices = devices::Client(Object {
        capability: devices,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let reply = devices.random_device(&mut words, |_, _| ())?;
    let device = reply.get()?.device_slot(&reply.capabilities());
    let device = device.and_then(OwnedSlot::take).ok_or(Error::Malformed)?;
    Ok(Some(device))
}

/// 32 bytes from the device `source`.
fn fresh(source: &OwnedSlot) -> Result<[u8; 32], Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut device = random::Client(Object::new(source.number()));
    let reply = device.bytes(&mut words, |mut params, _| params.set_count(32))?;
    let data = reply.get()?.get_data().map_err(|_| Error::Malformed)?;
    data.try_into().map_err(|_| Error::Malformed)
}

/// What every client has. Without a device, there is no supply.
struct Service {
    supply: Option<Supply>,
}

/// The generator, and the device it takes its randomness from.
struct Supply {
    source: OwnedSlot,
    generator: Generator,
    /// When something was last mixed in, and after how long it is time to do it again, in
    /// units of the clock.
    mixed: u64,
    mix_after: u64,
}

impl Supply {
    fn new(source: OwnedSlot, mix_after: u64) -> Self {
        let seed = fresh(&source).expect("random: the device's first bytes");
        Supply {
            source,
            generator: Generator::new(seed),
            mixed: sys::time(),
            mix_after,
        }
    }

    /// Mix something new in, if it is time to. What there is does without, if the device
    /// has nothing.
    fn mix(&mut self) {
        let now = sys::time();
        if now - self.mixed < self.mix_after {
            return;
        }
        self.mixed = now;
        match fresh(&self.source) {
            Ok(fresh) => self.generator.mix(&fresh),
            Err(error) => println!("nothing new from the device: {error:?}"),
        }
    }
}

impl random::Server for Service {
    fn bytes(
        &mut self,
        request: &Request,
        params: methods::bytes_params::Reader,
        results: methods::bytes_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let none = || Exception::failed("this machine has no random device");
        let supply = self.supply.as_mut().ok_or_else(none)?;
        let count = params.get_count();
        // The answer's own words, the results' pointer, and the bytes.
        if RETURN_WORDS + 1 + (count as usize).div_ceil(8) > request.room {
            return Err(Exception::failed("more than the answer has room for"));
        }

        supply.mix();
        supply.generator.fill(results.init_data(count));
        Ok(())
    }
}
