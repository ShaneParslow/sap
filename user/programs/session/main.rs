//! Serves a session (`interfaces/system/session.capnp`): hands whoever has it the
//! capabilities that somebody who uses the machine may have, which the boot request gave
//! this program for that. It does nothing with them itself, and isn't in the way of calls on
//! them.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `session`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod session_capnp {
        include!(concat!(env!("OUT_DIR"), "/session/session_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::session_capnp::session_bootstrap;
use sap_interfaces::component_capnp::NO_IMPORT;
use sap_interfaces::rpc::session;
use sap_interfaces::session_capnp::session as methods;
use sap_process::process_slot;
use sap_rpc::{Exception, Give, Gives, Listener, NoChannels, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::slots::slot;
use sap_rt::{account, startup, untyped};

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<session_bootstrap::Reader>()
        .expect("session: bootstrap message");
    let import = |index| startup::import(startup, index).expect("session: no such import");
    let granted = |index| (index != NO_IMPORT).then(|| import(index));

    // A reply object, from a page of its account.
    let page = startup.free.start;
    let reply = page + 1;
    let allocated = account::allocate(process_slot::ACCOUNT, 12, slot(page));
    allocated.expect("session: a page of its account");
    let made = untyped::retype(page, object::REPLY, 0, slot(reply), 1);
    made.expect("session: a reply object");

    let mut service = Session {
        launcher: import(bootstrap.get_launcher()),
        power: granted(bootstrap.get_power()),
        power_at_once: granted(bootstrap.get_power_at_once()),
    };
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply,
        space: process_slot::CNODE,
        // It has no objects of its own to give.
        outgoing: 0,
        // No call brings capabilities.
        window: Window::NONE,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut NoChannels, &mut answer, |request, answer| {
        session::serve(&mut service, request, answer)
    });
    panic!("session: receive: {error:?}");
}

/// What the session has, by the slots of the capabilities.
struct Session {
    launcher: usize,
    power: Option<usize>,
    power_at_once: Option<usize>,
}

/// The capability in slot `granted` to give, if there is one.
fn copy(granted: Option<usize>) -> Result<Give, Exception> {
    let none = || Exception::failed("not this session's to do");
    granted.map(Give::copy).ok_or_else(none)
}

impl session::Server for Session {
    fn launcher(
        &mut self,
        _: &Request,
        _: methods::launcher_params::Reader,
        mut results: methods::launcher_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        results.give_launcher(gives, Give::copy(self.launcher));
        Ok(())
    }

    fn power(
        &mut self,
        _: &Request,
        _: methods::power_params::Reader,
        mut results: methods::power_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        results.give_power(gives, copy(self.power)?);
        Ok(())
    }

    fn power_at_once(
        &mut self,
        _: &Request,
        _: methods::power_at_once_params::Reader,
        mut results: methods::power_at_once_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        results.give_power(gives, copy(self.power_at_once)?);
        Ok(())
    }
}
