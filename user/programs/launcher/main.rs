//! The launcher (`interfaces/system/launcher.capnp`): keeps launch entries and
//! starts programs from them.
//!
//! It gets a storage account as its own state, as the programs it starts do from
//! it, and keeps everything there (`entries`): it can be stopped and started
//! again like any of them, and a launcher in another one's entry works the same.
//! Programs it starts through its supervisor and the resolver (`run`), neither of
//! which knows about entries or the store.
//!
//! It serves one call at a time, a program's whole run included.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod entries;
mod run;

/// Generated from the component schema of `launcher`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod launcher_capnp {
        include!(concat!(env!("OUT_DIR"), "/launcher/launcher_capnp.rs"));
    }
    include!(concat!(env!("OUT_DIR"), "/rpc.rs"));
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::launcher_capnp::launcher_bootstrap;
use sap_interfaces::launcher_capnp::launcher as methods;
use sap_interfaces::rpc::launcher;
use sap_process::process_slot;
use sap_rpc::{Exception, Gives, Listener, NoChannels, Request, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, startup, untyped};

use crate::entries::Entries;
use crate::run::{Accounts, Ended, Runner};

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

/// The longest name of an entry, and of a program, in bytes: two fit in a
/// request to the resolver, and a component's name in what the supervisor takes.
const MAX_NAME: usize = 32;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<launcher_bootstrap::Reader>()
        .expect("launcher: bootstrap message");
    let import = |index| startup::import(startup, index).expect("launcher: no such import");
    print::set_log(import(bootstrap.get_log()));

    let entries = Entries::open(
        import(bootstrap.get_state()),
        import(bootstrap.get_temporary()),
    );
    let mut service = Service {
        entries: entries.expect("launcher: its state"),
        runner: Runner::new(
            import(bootstrap.get_supervisor()),
            import(bootstrap.get_resolver()),
        ),
    };
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: new_reply(),
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        // No call on a launcher brings capabilities.
        window: Window::NONE,
    };
    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run(&mut [], &mut NoChannels, &mut answer, |request, answer| {
        launcher::serve(&mut service, request, answer)
    });
    panic!("launcher: receive: {error:?}");
}

/// A new reply object, from a page of the launcher's account.
fn new_reply() -> usize {
    let page = slots::alloc().expect("launcher: a slot");
    account::allocate(process_slot::ACCOUNT, 12, slot(page))
        .expect("launcher: a page of its account");

    let reply = slots::alloc().expect("launcher: a slot");
    untyped::retype(page, object::REPLY, 0, slot(reply), 1).expect("launcher: reply object");
    reply
}

struct Service {
    entries: Entries,
    runner: Runner,
}

/// The name in a call's params, if it can be one.
fn name<'a>(text: capnp::Result<capnp::text::Reader<'a>>) -> Result<&'a str, Exception> {
    let name = text?.to_str()?;
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Exception::failed("a name that is empty or too long"));
    }
    Ok(name)
}

impl launcher::Server for Service {
    fn add(
        &mut self,
        _: &Request,
        params: methods::add_params::Reader,
        _: methods::add_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let program = name(params.get_program())?;
        let name = name(params.get_name())?;
        let (storage, temporary) = (params.get_storage(), params.get_temporary());
        self.entries.add(name, program, storage, temporary)?;
        self.entries.save()
    }

    fn run(
        &mut self,
        _: &Request,
        params: methods::run_params::Reader,
        results: methods::run_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let entry = self.entries.find(name(params.get_name())?)?;
        let temporary = self.entries.temporary_for(&entry)?;
        let accounts = Accounts {
            state: entry.account.number(),
            temporary: temporary.number(),
        };
        let ended = self.runner.run(&entry.name, &entry.program, accounts);
        // What it made and didn't keep, however it ended.
        self.entries.collect(&entry)?;
        self.entries.save()?;

        let mut end = results.init_end();
        match ended? {
            Ended::Exited(code) => end.set_exited(code),
            Ended::Faulted(label) => end.set_faulted(label),
            Ended::Stopped => end.set_stopped(()),
        }
        Ok(())
    }

    fn remove(
        &mut self,
        _: &Request,
        params: methods::remove_params::Reader,
        _: methods::remove_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.entries.remove(name(params.get_name())?)?;
        self.entries.save()
    }

    fn usage(
        &mut self,
        _: &Request,
        params: methods::usage_params::Reader,
        mut results: methods::usage_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let entry = self.entries.find(name(params.get_name())?)?;
        let (used, limit) = self.entries.usage(&entry)?;
        results.set_used(used);
        results.set_limit(limit);
        Ok(())
    }
}
