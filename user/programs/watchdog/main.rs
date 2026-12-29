//! The driver of a board's watchdog: serves it, whose registers it gets from the device manager,
//! as a `Watchdog` (`interfaces/system/watchdog.capnp`). `registers` talks to the device, of which
//! each maker has its own; this file is the server around it.
//!
//! It winds the watchdog every few seconds, for as long as its clients asked for. So the
//! machine is also reset if this program doesn't get to run any more.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod registers;

use alloc::vec;

use sap_device::Driver;
use sap_interfaces::device_capnp::driver_bootstrap;
use sap_interfaces::rpc::watchdog;
use sap_interfaces::watchdog_capnp::watchdog as methods;
use sap_process::process_slot;
use sap_rpc::{Answer, Answered, Exception, Gives, Listener, Request, Serve, Window};
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, MAX_ANSWER};
use sap_rt::objects::Pool;
use sap_rt::timer::Alarm;
use sap_rt::{println, sys};

use registers::{Maker, Period, Registers};

/// Seconds from one winding to the next: well within the 16 that a watchdog takes to run
/// down, so that a machine which is merely busy isn't reset.
const INTERVAL: u64 = 4;

/// How many objects a client may use on its channel: the watchdog, and it may bring that
/// more than once.
const OBJECTS: usize = 2;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record, and nothing ran yet.
    let driver = unsafe { Driver::start(startup_record) };

    let maker = driver.bootstrap::<driver_bootstrap::Owned, _>(|bootstrap| {
        let matched = bootstrap.get_matched().ok()?;
        Maker::of(matched.to_str().ok()?)
    });
    let maker = maker.expect("watchdog: a known maker");
    let address = driver.device.registers(0).expect("watchdog: its registers");
    // SAFETY: the page is mapped for good, and the device manager found the registers of
    // this maker's watchdog there.
    let registers = unsafe { Registers::new(address, maker) };

    let mut channels = Acceptor::new(OBJECTS);
    let timer = channels.timer().expect("watchdog: a timer");
    let mut service = Service {
        registers,
        alarm: Alarm::new(timer.number()),
        timer_hz: driver.startup.timer_hz,
        until: None,
    };

    let reply = Pool::new(object::REPLY).take();
    let listener = Listener {
        endpoint: driver.endpoint,
        reply: reply.expect("watchdog: a reply object"),
        space: process_slot::CNODE,
        // It has no objects to give, and no call brings any.
        outgoing: 0,
        window: Window::NONE,
    };
    let mut answer = vec![0; MAX_ANSWER];
    let error = listener.run_with(&mut channels, &mut answer, &mut service);
    panic!("watchdog: receive: {error:?}");
}

/// The watchdog, as every client has it.
struct Service {
    registers: Registers,
    /// Signals when it is to be wound again.
    alarm: Alarm,
    /// Units of time in a second.
    timer_hz: u64,
    /// The time until which the machine isn't to be reset, once somebody has asked.
    until: Option<u64>,
}

impl Service {
    /// Wind the watchdog if the machine is to go on, and have it reset the machine if the
    /// time that was asked for is over.
    fn wind(&mut self) {
        let Some(until) = self.until else {
            return;
        };
        let now = sys::time();
        if now >= until {
            self.registers.wind(Period::Second);
            return;
        }

        self.registers.wind(Period::SixteenSeconds);
        let next = until.min(now + INTERVAL * self.timer_hz);
        let set = self.alarm.signal_by(next);
        set.expect("watchdog: its timer");
    }
}

impl watchdog::Server for Service {
    fn keep(
        &mut self,
        _: &Request,
        params: methods::keep_params::Reader,
        _: methods::keep_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let seconds = params.get_seconds();
        if seconds == 0 {
            println!("the machine is reset, as asked");
        }
        self.until = Some(sys::time() + u64::from(seconds) * self.timer_hz);
        self.wind();
        Ok(())
    }
}

impl Serve for Service {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        watchdog::serve(self, request, answer)
    }

    fn signalled(&mut self) {
        self.wind();
    }
}
