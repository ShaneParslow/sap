//! Running an entry's program: a composition of its own through the supervisor
//! (`Supervisor.compose`), filled by the resolver, with the entry's storage
//! account as the program's argument `state`, a temporary one as `temporary` if it
//! declares that, and the launcher's log as its `log`. An installed program's manifest and
//! image go with that. The composition ends with the program, or with the launcher.
//!
//! The main thread starts and stops them; others wait for one each (`running`).

use alloc::vec;

use sap_interfaces::component_capnp::manifest;
use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::resolver_capnp::catalog_entry;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::rpc::{compositions, instance, resolver, supervisor};
use sap_interfaces::supervisor_capnp::{OnEnd, end};
use sap_process::process_slot;
use sap_rpc::{Error, Exception, Kind, Object, Stash, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::channels::{MAX_CALL, Room};
use sap_rt::endpoint::Give;
use sap_rt::slots::{self, OwnedSlot, slot};

use crate::entries::Entry;
use crate::installed::Contents;
use crate::read_message;

/// Where the channel to the resolver is mapped.
const CHANNEL: usize = 0x30_0000_0000;

/// What is passed for a composition, by index.
const PASSED_STATE: u32 = 0;
const PASSED_TEMPORARY: u32 = 1;
const PASSED_IMAGE: u32 = 2;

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
    /// For the channel to the resolver: a program's manifest may be longer than a call
    /// through the kernel.
    room: Room,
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
        let room = slots::alloc_range(Room::slots(1)).expect("launcher: slots");
        Runner {
            supervisor,
            resolver,
            room: Room::new(room, CHANNEL, 1).expect("launcher: room for a channel"),
            window: Window {
                space: process_slot::CNODE,
                first: slots::alloc_range(COUNT).expect("launcher: slots"),
                count: COUNT,
            },
        }
    }

    /// Start the program of `entry`, which is `program` if it is an installed one, as the
    /// component of that name, with `accounts`.
    pub fn start(
        &self,
        entry: &Entry,
        program: Option<&Contents>,
        accounts: Accounts,
    ) -> Result<Composition, Exception> {
        let image = program.map(|program| program.image.as_ref().ok_or_else(no_image));
        let image = image.transpose()?;
        let composition = self.compose(accounts, image)?;
        self.resolve(&composition, entry, program)?;

        let mut client = compositions::Client(Object::new(composition.compositions.number()));
        let mut words = WORDS;
        let enacted = client.enact(&mut words, |_, _| ());
        enacted.map_err(unanswered)?;
        Ok(composition)
    }

    /// A new composition, whose components may be given `accounts`, and may have the image
    /// `image`: passed in this order (`PASSED_STATE` and after).
    fn compose(
        &self,
        accounts: Accounts,
        image: Option<&OwnedSlot>,
    ) -> Result<Composition, Exception> {
        let accounts = [accounts.state, accounts.temporary];
        let all = accounts.into_iter().chain(image.map(OwnedSlot::number));
        let mut client = supervisor::Client(Object {
            capability: self.supervisor,
            window: self.window,
        });
        let mut words = WORDS;
        let reply = client.compose(&mut words, |params, gives| {
            let mut passed = params.init_passed(all.clone().count() as u32);
            for (i, capability) in all.enumerate() {
                let mut entry = passed.reborrow().get(i as u32);
                entry.give_capability(gives, Give::copy(capability));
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

    /// Have the resolver fill `composition` with the program of `entry`, which is `program`
    /// if it is an installed one, and what it needs.
    fn resolve(
        &self,
        composition: &Composition,
        entry: &Entry,
        program: Option<&Contents>,
    ) -> Result<(), Exception> {
        let mut answer = WORDS;
        let opened = self.room.open(0, self.resolver, &mut answer);
        let opened = opened.map_err(|_| no_resolver())?;
        let mut connection = opened.connect(Window::NONE, Stash::none());
        let mut words = vec![0; MAX_CALL];
        let on_resolver = connection.adopt(Give::copy(self.resolver), &mut words);
        let on_resolver = on_resolver.map_err(|_| no_resolver())?;

        let mut client = resolver::Client(connection.object(&on_resolver));
        let mut described = Ok(());
        let resolved = client.resolve(&mut words, |mut params, gives| {
            let to = composition.compositions.number();
            params.give_compositions(gives, Give::copy(to));
            if let Some(program) = program {
                let entry = params.reborrow().init_programs(1).get(0);
                described = describe_program(entry, &program.manifest);
            }
            describe(params, entry);
        });
        described?;
        resolved.map(drop).map_err(unanswered)
    }
}

/// Write the program with `manifest`, whose image is passed for the composition, into
/// `entry`.
fn describe_program(mut entry: catalog_entry::Builder, manifest: &[u8]) -> Result<(), Exception> {
    entry.set_image(PASSED_IMAGE);
    read_message(manifest, |message| {
        let manifest = message.get_root::<manifest::Reader>()?;
        Ok(entry.set_manifest(manifest)?)
    })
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
    state.set_passed(PASSED_STATE);

    let mut temporary = routes.reborrow().get(1);
    temporary.set_field("temporary");
    temporary.set_if_declared(true);
    temporary.set_passed(PASSED_TEMPORARY);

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

fn no_image() -> Exception {
    Exception::failed("the program's image is gone")
}

fn no_resolver() -> Exception {
    Exception::new(Kind::Disconnected, "the resolver doesn't answer")
}

/// Why there is no program to run: what the supervisor or the resolver said, if they
/// did.
fn unanswered(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        _ => Exception::new(Kind::Disconnected, "the supervisor doesn't answer"),
    }
}
