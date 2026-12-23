//! Running an entry's program: a composition of its own through the supervisor
//! (`Supervisor.compose`), filled by the resolver, with the entry's storage
//! account as the program's argument `state`, a temporary one as `temporary` if it
//! declares that, and the launcher's log as its `log`. The composition ends with the
//! program, or with the launcher.

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::methods::{compositions, instance, resolver, supervisor};
use sap_interfaces::resolver_capnp;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::supervisor_capnp::instance::wait_results;
use sap_interfaces::supervisor_capnp::{OnEnd, Status, end};
use sap_interfaces::words;
use sap_ring::as_bytes_mut;
use sap_rpc::{Exception, Kind};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::{self, Give};
use sap_rt::slots::{self, slot};

/// How a program ended (`supervisor.capnp`'s `End`).
pub enum Ended {
    Exited(u64),
    Faulted(u64),
    Stopped,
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
    /// The two slots of the composition that runs.
    slots: usize,
}

/// A composition of the launcher's, stopped when dropped before its end.
struct Composition {
    /// The capability to add to it, and the one to wait for it and stop it.
    compositions: usize,
    handle: usize,
}

impl Runner {
    /// With the capabilities to the supervisor and the resolver.
    pub fn new(supervisor: usize, resolver: usize) -> Self {
        Runner {
            supervisor,
            resolver,
            slots: slots::alloc_range(2).expect("launcher: slots"),
        }
    }

    /// Run `program` as the component `name`, with `accounts`, until it ends.
    pub fn run(&self, name: &str, program: &str, accounts: Accounts) -> Result<Ended, Exception> {
        let composition = self.compose(accounts)?;
        self.resolve(&composition, name, program)?;
        let enact = compositions::ENACT;
        call(composition.compositions, enact, &[], &[]).and_then(supervised)?;
        composition.wait()
    }

    /// A new composition, whose components may be given `accounts`.
    fn compose(&self, accounts: Accounts) -> Result<Composition, Exception> {
        let (programs, count) = endpoint::receive_window();
        endpoint::set_receive_window(slot(self.slots), 2);
        let passed = [accounts.state, accounts.temporary].map(Give::copy);
        let status = call(self.supervisor, supervisor::COMPOSE, &[], &passed);
        endpoint::set_receive_window(programs, count);
        status.and_then(supervised)?;

        Ok(Composition {
            compositions: self.slots,
            handle: self.slots + 1,
        })
    }

    /// Have the resolver fill `composition` with `program`, and what it needs.
    fn resolve(
        &self,
        composition: &Composition,
        name: &str,
        program: &str,
    ) -> Result<(), Exception> {
        let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
        let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
        let mut message = Builder::new(&mut allocator);
        let request = message
            .init_root::<resolve_params::Builder>()
            .init_request();

        let mut wanted = request.init_components(1).get(0);
        wanted.set_name(name);
        wanted.set_program(program);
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

        let mut out = [0usize; MAX_MESSAGE_LENGTH];
        let length = words::pack(&message, &mut out).expect("launcher: names that fit a request");
        let gives = [Give::copy(composition.compositions)];
        let status = call(self.resolver, resolver::RESOLVE, &out[..length], &gives)?;
        let why = match u16::try_from(status).map(resolver_capnp::Status::try_from) {
            Ok(Ok(resolver_capnp::Status::Ok)) => return Ok(()),
            Ok(Ok(resolver_capnp::Status::NoSuchProgram)) => "no such program",
            Ok(Ok(resolver_capnp::Status::Unresolved)) => "nothing serves what the program needs",
            _ => "a program that a launcher can't start",
        };
        Err(Exception::failed(why))
    }
}

impl Composition {
    /// Wait for it to end.
    fn wait(&self) -> Result<Ended, Exception> {
        let mut out = [0usize; 8];
        let reply = endpoint::call(self.handle, instance::WAIT, &[], &[], &mut out);
        let info = reply.map_err(unanswered)?.info;
        supervised(info.label())?;

        let segment = [words::bytes(&out[..info.length()])];
        let message = words::reader(&segment);
        let end = message.get_root::<wait_results::Reader>()?.get_end()?;
        Ok(match end.which() {
            Ok(end::Exited(code)) => Ended::Exited(code),
            Ok(end::Faulted(label)) => Ended::Faulted(label),
            _ => Ended::Stopped,
        })
    }
}

impl Drop for Composition {
    fn drop(&mut self) {
        // Once it has ended and was waited for, the handle is gone, and these
        // calls do nothing.
        let _ = call(self.handle, instance::STOP, &[], &[]);
        let _ = call(self.handle, instance::WAIT, &[], &[]);
        let _ = slot(self.compositions).delete();
        let _ = slot(self.handle).delete();
    }
}

/// Call `capability` with a plain message (`interfaces/README.md`): the label of
/// the reply.
fn call(
    capability: usize,
    label: usize,
    words: &[usize],
    gives: &[Give],
) -> Result<usize, Exception> {
    let reply = endpoint::call(capability, label, words, gives, &mut []);
    Ok(reply.map_err(unanswered)?.info.label())
}

fn unanswered(_: sap_rt::sys::Error) -> Exception {
    Exception::new(Kind::Disconnected, "the supervisor doesn't answer")
}

/// Whether the supervisor did what a call asked, by the `label` of its reply.
fn supervised(label: usize) -> Result<(), Exception> {
    let why = match u16::try_from(label).map(Status::try_from) {
        Ok(Ok(Status::Ok)) => return Ok(()),
        Ok(Ok(Status::OverLimit)) => "more memory than the launcher has",
        Ok(Ok(Status::Full)) => "too many programs run",
        _ => "the supervisor couldn't start it",
    };
    Err(Exception::new(Kind::Overloaded, why))
}
