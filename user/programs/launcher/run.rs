//! Running an entry's program: a composition of its own through the supervisor
//! (`Supervisor.compose`), filled by the resolver, with the entry's storage
//! account as the program's argument `state`, a temporary one as `temporary` if it
//! declares that, and the launcher's log as its `log`. The composition ends with the
//! program, or with the launcher.
//!
//! The main thread starts and stops them; others wait for one each (`running`).

use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::rpc::{compositions, instance, resolver, supervisor};
use sap_interfaces::supervisor_capnp::{OnEnd, end};
use sap_process::process_slot;
use sap_rpc::{Error, Exception, Kind, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, OwnedSlot, slot};

use crate::entries::Entry;

/// Memory for the messages of one call.
const WORDS: [u64; MAX_MESSAGE_LENGTH] = [0; MAX_MESSAGE_LENGTH];

/// How a program ended (`supervisor.capnp`'s `End`).
#[derive(Clone, Copy)]
pub enum Ended {
    Exited(u64),
    Faulted(u64),
    Stopped,
    NotStarted(StartFailure),
}

impl Ended {
    pub fn write(self, mut end: end::Builder) {
        match self {
            Ended::Exited(code) => end.set_exited(code),
            Ended::Faulted(label) => end.set_faulted(label),
            Ended::Stopped => end.set_stopped(()),
            Ended::NotStarted(why) => end.set_not_started(why),
        }
    }
}

/// The storage accounts for one run of a program, by their slots, in the order they
/// are passed for its composition.
pub struct Accounts {
    pub state: usize,
    pub temporary: usize,
}

pub struct Runner {
    supervisor: usize,
    resolver: usize,
    /// Where the two capabilities to a new composition arrive.
    window: Window,
}

/// A composition of the launcher's, stopped when dropped before its end.
pub struct Composition {
    /// The capability to add to it, and the one to wait for it and stop it.
    compositions: OwnedSlot,
    handle: OwnedSlot,
}

impl Runner {
    /// With the capabilities to the supervisor and the resolver.
    pub fn new(supervisor: usize, resolver: usize) -> Self {
        const COUNT: usize = 2;
        Runner {
            supervisor,
            resolver,
            window: Window {
                space: process_slot::CNODE,
                first: slots::alloc_range(COUNT).expect("launcher: slots"),
                count: COUNT,
            },
        }
    }

    /// Start the program of `entry` as the component of that name, with `accounts`.
    pub fn start(&self, entry: &Entry, accounts: Accounts) -> Result<Composition, Exception> {
        let composition = self.compose(accounts)?;
        self.resolve(&composition, entry)?;

        let mut client = compositions::Client(Object::new(composition.compositions.number()));
        let mut words = WORDS;
        let enacted = client.enact(&mut words, |_, _| ());
        enacted.map_err(unanswered)?;
        Ok(composition)
    }

    /// A new composition, whose components may be given `accounts`.
    fn compose(&self, accounts: Accounts) -> Result<Composition, Exception> {
        let mut client = supervisor::Client(Object {
            capability: self.supervisor,
            window: self.window,
        });
        let mut words = WORDS;
        let reply = client.compose(&mut words, |params, gives| {
            let mut passed = params.init_passed(2);
            for (i, account) in [accounts.state, accounts.temporary].into_iter().enumerate() {
                let mut entry = passed.reborrow().get(i as u32);
                entry.give_capability(gives, Give::copy(account));
            }
        });
        let reply = reply.map_err(unanswered)?;
        let results = reply.get().map_err(unanswered)?;

        let capabilities = reply.capabilities();
        Ok(Composition {
            compositions: take(results.compositions_slot(&capabilities))?,
            handle: take(results.instance_slot(&capabilities))?,
        })
    }

    /// Have the resolver fill `composition` with the program of `entry`, and what it
    /// needs.
    fn resolve(&self, composition: &Composition, entry: &Entry) -> Result<(), Exception> {
        let mut client = resolver::Client(Object::new(self.resolver));
        let mut words = WORDS;
        let resolved = client.resolve(&mut words, |mut params, gives| {
            let to = composition.compositions.number();
            params.give_compositions(gives, Give::copy(to));
            describe(params, entry);
        });
        resolved.map(drop).map_err(unanswered)
    }
}

/// Write a request for the program of `entry` into `params`: its arguments are the
/// accounts passed for the composition, and the launcher's own log.
fn describe(params: resolve_params::Builder, entry: &Entry) {
    let mut wanted = params.init_request().init_components(1).get(0);
    wanted.set_name(&entry.name);
    wanted.set_program(&entry.program);
    if !entry.settings.is_empty() {
        wanted.set_settings(&entry.settings);
    }
    wanted.set_on_end(OnEnd::EndComposition);

    let mut routes = wanted.init_routes(3);
    let mut state = routes.reborrow().get(0);
    state.set_field("state");
    state.set_passed(0);

    let mut temporary = routes.reborrow().get(1);
    temporary.set_field("temporary");
    temporary.set_if_declared(true);
    temporary.set_passed(1);

    let mut log = routes.get(2);
    log.set_field("log");
    let mut export = log.init_export();
    export.set_component("log");
    export.set_name("log");
}

impl Composition {
    /// Have it stopped, which whoever waits for it hears.
    pub fn stop(&self) -> Result<(), Exception> {
        let mut client = instance::Client(Object::new(self.handle.number()));
        let mut words = WORDS;
        client
            .stop(&mut words, |_, _| ())
            .map(drop)
            .map_err(unanswered)
    }

    /// Have it end in good order, which whoever waits for it hears.
    pub fn finish(&self) -> Result<(), Exception> {
        let mut client = instance::Client(Object::new(self.handle.number()));
        let mut words = WORDS;
        client
            .finish(&mut words, |_, _| ())
            .map(drop)
            .map_err(unanswered)
    }

    /// Wait for it to end.
    pub fn wait(&self) -> Result<Ended, Exception> {
        let mut words = WORDS;
        let mut client = instance::Client(Object::new(self.handle.number()));
        let reply = client.wait(&mut words, |_, _| ()).map_err(unanswered)?;
        let end = reply.get().map_err(unanswered)?.get_end()?;
        Ok(match end.which() {
            Ok(end::Exited(code)) => Ended::Exited(code),
            Ok(end::Faulted(label)) => Ended::Faulted(label),
            Ok(end::NotStarted(why)) => Ended::NotStarted(why.unwrap_or(StartFailure::Failed)),
            _ => Ended::Stopped,
        })
    }
}

impl Drop for Composition {
    fn drop(&mut self) {
        // Once it has ended and was waited for, the handle is gone, and these
        // calls do nothing.
        if self.stop().is_ok() {
            let _ = self.wait();
        }
    }
}

/// The capability that arrived in slot `arrived`, in a slot of its own.
fn take(arrived: Option<usize>) -> Result<OwnedSlot, Exception> {
    let missing = || Exception::new(Kind::Disconnected, "the supervisor gave no capability");
    let taken = OwnedSlot::empty()
        .ok_or_else(|| Exception::new(Kind::Overloaded, "the launcher has no more slots"))?;
    let arrived = arrived.ok_or_else(missing)?;
    let moved = slot(taken.number()).move_from(slot(arrived));
    moved.map_err(|_| missing())?;
    Ok(taken)
}

/// Why there is no program to run: what the supervisor or the resolver said, if they
/// did.
fn unanswered(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        _ => Exception::new(Kind::Disconnected, "the supervisor doesn't answer"),
    }
}
