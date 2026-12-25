//! Calls on a composition (`Compositions`,
//! `interfaces/system/supervisor.capnp`): adding a planned component to it,
//! and starting what was added. The supervisor behind it checks each
//! component; the resolver only describes them.
//!
//! The calls go through a channel to the supervisor, as descriptions may be longer than
//! a call through the kernel.

use alloc::boxed::Box;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::rpc::compositions;
use sap_interfaces::supervisor_capnp::{component, route};
use sap_process::{parent, process_slot};
use sap_rpc::{CALL_WORDS, Connection, Error, Import, Stash, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::channels::{MAX_CALL, Room};
use sap_rt::endpoint::{self, Give};
use sap_rt::slots;

use crate::plan::{Planned, Route};
use crate::{Refused, refused};

/// Whether the capability in slot `cap`, which a client passed, is one to
/// `Compositions`, as the supervisor says who serves them. Anything else isn't
/// called: a client's own endpoint might never answer.
fn is_one(cap: usize) -> bool {
    let give = [Give::copy(cap)];
    let mut interface = [0];
    let reply = endpoint::call(
        process_slot::PARENT,
        parent::INTERFACE,
        &[],
        &give,
        &mut interface,
    );
    reply.is_ok_and(|reply| reply.info.label() == 0) && interface[0] == compositions::INTERFACE
}

/// The resolver's channel to its supervisor.
pub struct Supervisor {
    connection: Connection<'static>,
    /// For the messages of a call.
    words: Vec<u64>,
}

impl Supervisor {
    /// Open it with `capability`, any one to the supervisor. It is there for as long as
    /// the resolver runs.
    pub fn new(capability: usize) -> Self {
        let first = slots::alloc_range(Room::slots(1)).expect("resolver: slots");
        let room = Room::new(first, 1).expect("resolver: room for a channel");
        let room: &Room = Box::leak(Box::new(room));
        // Its answers are short.
        let buffer = Box::leak(Box::new([0; MAX_MESSAGE_LENGTH]));
        let opened = room.open(0, capability, buffer);
        let opened = opened.expect("resolver: a channel to its supervisor");
        Supervisor {
            connection: opened.connect(Window::NONE, Stash::none()),
            words: vec![0; MAX_CALL],
        }
    }

    /// The composition that the capability in slot `cap` is to.
    pub fn composition(&mut self, cap: usize) -> Result<Composition<'_>, Refused> {
        if !is_one(cap) {
            let why = "what it passed isn't a composition of this supervisor's";
            return Err(refused(why));
        }
        let object = self.connection.adopt(Give::copy(cap), &mut self.words);
        Ok(Composition {
            object: Some(object.map_err(|error| failed("using the composition", error))?),
            supervisor: self,
        })
    }
}

/// Why `what` failed, as `error` says.
fn failed(what: &str, error: Error) -> Refused {
    match error {
        Error::Exception(exception) => Refused {
            kind: exception.kind,
            why: format!("{what}: {}", exception.reason()),
        },
        error => refused(format!("{what}: {error:?}")),
    }
}

/// A composition to add to, for as long as this is there.
pub struct Composition<'a> {
    supervisor: &'a mut Supervisor,
    /// It on the connection; none only when this is dropped.
    object: Option<Import>,
}

impl Drop for Composition<'_> {
    fn drop(&mut self) {
        if let Some(object) = self.object.take() {
            let _ = self.supervisor.connection.release(object);
        }
    }
}

impl Composition<'_> {
    /// Call `Compositions` with `call`, which is `what`.
    fn call(
        &mut self,
        what: &str,
        call: impl FnOnce(
            &mut compositions::Client<sap_rpc::OnConnection<'_, 'static>>,
            &mut [u64],
        ) -> Result<(), Error>,
    ) -> Result<(), Refused> {
        let Supervisor { connection, words } = &mut *self.supervisor;
        let object = self.object.as_ref().expect("resolver: a composition");
        let mut client = compositions::Client(connection.object(object));
        call(&mut client, words).map_err(|error| failed(what, error))
    }

    /// Add `planned[index]`, with the bootstrap message `bootstrap`.
    pub fn add(
        &mut self,
        planned: &[Planned],
        index: usize,
        bootstrap: &[u8],
    ) -> Result<(), Refused> {
        let name = &planned[index].name;

        let mut scratch = vec![0u8; most_words(&planned[index], bootstrap) * 8];
        let mut allocator = SingleSegmentAllocator::new(&mut scratch);
        let mut message = Builder::new(&mut allocator);
        let mut component = message.init_root::<component::Builder>();
        describe(component.reborrow(), planned, index, bootstrap)
            .map_err(|_| refused(format!("{name}: a malformed manifest")))?;

        // The params have a pointer to it.
        let component = component.into_reader();
        let length = component.total_size().map(|size| size.word_count as usize);
        if !length.is_ok_and(|length| CALL_WORDS + 1 + length <= MAX_CALL) {
            return Err(refused(format!("{name} is too large for one call")));
        }
        self.call(&format!("adding {name}"), |client, words| {
            let mut described = Ok(());
            let added = client.add(words, |mut params, _| {
                described = params.set_component(component);
            });
            described.map_err(|_| Error::Malformed)?;
            added.map(drop)
        })
    }

    /// Start everything added to it.
    pub fn enact(&mut self) -> Result<(), Refused> {
        self.call("starting it", |client, words| {
            client.enact(words, |_, _| ()).map(drop)
        })
    }
}

/// More words than the description of `planned` with `bootstrap` can take: no names in it
/// are longer than `MAX_NAME` (`catalog`, `plan`).
fn most_words(planned: &Planned, bootstrap: &[u8]) -> usize {
    /// What there is one of, and for each route, its struct and those it points to.
    const FIXED: usize = 64;
    const EACH: usize = 8;
    /// A name, with the byte that ends it.
    const NAME: usize = parent::MAX_NAME / 8 + 1;

    // Its exports, parameters, limits and image's hash are copied from there.
    let manifest = planned.program.manifest.total_size();
    let manifest = manifest.map_or(0, |size| size.word_count as usize);
    let routes = planned.routes.len() * (EACH + 2 * NAME);
    FIXED + bootstrap.len().div_ceil(8) + NAME + manifest + routes
}

/// Fill in `component` for `planned[index]`: its limits, format and exports are
/// what its manifest declares, its imports what the plan binds them to. Fails if
/// the manifest can't be read.
fn describe(
    mut component: component::Builder,
    planned: &[Planned],
    index: usize,
    bootstrap: &[u8],
) -> capnp::Result<()> {
    let this = &planned[index];
    let manifest = this.program.manifest;

    component.set_name(this.name.as_str());
    component.set_image_hash(manifest.get_image_hash()?);
    if let Some(passed) = this.program.image {
        component.reborrow().init_image().set_passed(passed);
    }
    component.set_bootstrap(bootstrap);
    component.set_on_end(this.on_end);
    component.set_limits(manifest.get_limits()?)?;
    component.set_takes_channels(manifest.get_takes_channels());
    component.set_finishes(manifest.get_finishes());
    component.set_format(manifest.get_format());
    let mut parameters = component.reborrow().init_parameters();
    parameters.set_as(manifest.get_parameters())?;

    let declared = manifest.get_exports()?;
    let mut exports = component.reborrow().init_exports(declared.len());
    for (i, export) in declared.iter().enumerate() {
        let mut entry = exports.reborrow().get(i as u32);
        entry.set_name(export.get_name()?);
        entry.set_interface(export.get_interface());
        entry.set_has_parts(export.get_has_parts());
    }

    let routes = this.routes.iter();
    let routes = routes.filter(|route| !matches!(route, Route::None));
    let mut imports = component.init_imports(routes.clone().count() as u32);
    for (i, route) in routes.enumerate() {
        let entry = imports.reborrow().get(i as u32);
        describe_route(entry, route, planned);
    }
    Ok(())
}

/// Fill in `entry` for an import bound to `route`; `planned` is the plan the
/// route is of.
fn describe_route(mut entry: route::Builder, route: &Route, planned: &[Planned]) {
    let mut set_client = |component: &str, name: &str, interface: u64, part: u16| {
        let mut client = entry.reborrow().init_client();
        client.set_component(component);
        client.set_name(name);
        client.set_interface(interface);
        client.set_part(part);
    };

    match route {
        Route::Export {
            provider,
            name,
            interface,
            part,
        } => set_client(&planned[*provider].name, name, *interface, *part),

        Route::External {
            component,
            name,
            interface,
            part,
        } => set_client(component, name, *interface, *part),

        Route::Serve => entry.set_serve(()),
        Route::Passed(index) => entry.set_passed(*index),
        Route::Held(name) => entry.init_held().set_name(name.as_str()),
        Route::Supervisor => entry.set_supervisor(()),
        Route::None => unreachable!("not an import"),
    }
}
