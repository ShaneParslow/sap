//! The driver of the watchdog in Allwinner's D1: serves it, whose registers it gets as an
//! argument, as a `Watchdog` (`interfaces/system/watchdog.capnp`). `registers` talks to the
//! device; this file is the server around it.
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

/// Generated from the component schema of `allwinner-watchdog`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod allwinner_watchdog_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/allwinner-watchdog/allwinner_watchdog_capnp.rs"
        ));
    }
}

use alloc::vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::allwinner_watchdog_capnp::allwinner_watchdog_bootstrap;
use sap_interfaces::rpc::watchdog;
use sap_interfaces::watchdog_capnp::watchdog as methods;
use sap_process::process_slot;
use sap_rpc::{Answer, Answered, Exception, Gives, Listener, Request, Serve, Window};
use sap_rt::abi::{object, rights};
use sap_rt::channels::{Acceptor, MAX_ANSWER};
use sap_rt::objects::Pool;
use sap_rt::runtime::{self, Resources};
use sap_rt::timer::Alarm;
use sap_rt::{mapping, print, println, startup, sys};

use registers::{Period, Registers};

/// Seconds from one winding to the next: well within the 16 that the watchdog takes to run
/// down, so that a machine which is merely busy isn't reset.
const INTERVAL: u64 = 4;

/// How many objects a client may use on its channel: the watchdog, and it may bring that
/// more than once.
const OBJECTS: usize = 2;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<allwinner_watchdog_bootstrap::Reader>()
        .expect("allwinner-watchdog: bootstrap message");
    let import = |index| {
        let import = startup::import(startup, index);
        import.expect("allwinner-watchdog: no such import")
    };
    print::set_log(import(bootstrap.get_log()));

    let page = import(bootstrap.get_registers());
    let page = mapping::map_for_good(&[page], rights::READ | rights::WRITE);
    let page = page.expect("allwinner-watchdog: map its registers");
    // SAFETY: the page is mapped for good, and the device manager found the watchdog's
    // registers at that offset.
    let registers = unsafe { Registers::new(page + bootstrap.get_registers_offset() as usize) };

    let mut channels = Acceptor::new(OBJECTS);
    let timer = channels.timer().expect("allwinner-watchdog: a timer");
    let mut service = Service {
        registers,
        alarm: Alarm::new(timer.number()),
        timer_hz: startup.timer_hz,
        until: None,
    };

    let reply = Pool::new(object::REPLY).take();
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: reply.expect("allwinner-watchdog: a reply object"),
        space: process_slot::CNODE,
        // It has no objects to give, and no call brings any.
        outgoing: 0,
        window: Window::NONE,
    };
    let mut answer = vec![0; MAX_ANSWER];
    let error = listener.run_with(&mut channels, &mut answer, &mut service);
    panic!("allwinner-watchdog: receive: {error:?}");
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

        self.registers.wind(Period::Longest);
        let next = until.min(now + INTERVAL * self.timer_hz);
        let set = self.alarm.signal_by(next);
        set.expect("allwinner-watchdog: its timer");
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
