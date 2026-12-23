//! Calls on a composition (`Compositions`,
//! `interfaces/system/supervisor.capnp`): adding a planned component to it,
//! and starting what was added. The supervisor behind it checks each
//! component; the resolver only describes them.

use alloc::format;
use alloc::vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::supervisor_capnp::compositions::add_params;
use sap_interfaces::supervisor_capnp::{self, component, route};
use sap_interfaces::{methods, rpc, words};
use sap_process::{parent, process_slot};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::endpoint::{self, Give};

use crate::catalog::manifest_of;
use crate::plan::{Planned, Route};
use crate::{Refused, Status, refused};

/// The label of a reply that says a call on a composition worked.
const OK: usize = supervisor_capnp::Status::Ok as usize;

/// Whether the capability in slot `cap`, which a client passed, is one to
/// `Compositions`, as the supervisor says who serves them. Anything else isn't
/// called: a client's own endpoint might never answer.
pub fn is_one(cap: usize) -> bool {
    let give = [Give::copy(cap)];
    let mut interface = [0];
    let reply = endpoint::call(
        process_slot::PARENT,
        parent::INTERFACE,
        &[],
        &give,
        &mut interface,
    );
    reply.is_ok_and(|reply| reply.info.label() == 0)
        && interface[0] as u64 == rpc::compositions::INTERFACE
}

/// Add `planned[index]` to the composition the capability `compositions` is
/// to, with the bootstrap message `bootstrap`.
pub fn add(
    compositions: usize,
    planned: &[Planned],
    index: usize,
    bootstrap: &[u8],
) -> Result<(), Refused> {
    let name = &planned[index].name;

    let mut scratch = vec![0u8; most_words(&planned[index], bootstrap) * 8];
    let mut allocator = SingleSegmentAllocator::new(&mut scratch);
    let mut message = Builder::new(&mut allocator);
    let component = message.init_root::<add_params::Builder>().init_component();
    describe(component, planned, index, bootstrap)
        .map_err(|_| refused(Status::BadRequest, format!("{name}: a malformed manifest")))?;

    let mut out = [0usize; MAX_MESSAGE_LENGTH];
    let length = words::pack(&message, &mut out).ok_or_else(|| {
        let why = format!("{name} is too large for one call");
        refused(Status::BadRequest, why)
    })?;

    let add = methods::compositions::ADD;
    let reply = endpoint::call(compositions, add, &out[..length], &[], &mut [])
        .map_err(|e| refused(Status::Refused, format!("adding {name}: {e:?}")))?;
    let label = reply.info.label();
    if label != OK {
        let status = u16::try_from(label)
            .ok()
            .and_then(|label| supervisor_capnp::Status::try_from(label).ok());
        let why = format!("the composition refused {name}: {status:?}");
        return Err(refused(Status::Refused, why));
    }
    Ok(())
}

/// More words than the message that adds `planned` with `bootstrap` can take, though
/// it may be too long for a call.
fn most_words(planned: &Planned, bootstrap: &[u8]) -> usize {
    /// What there is one of, and for each export and route, its struct and those it
    /// points to.
    const FIXED: usize = 64;
    const EACH: usize = 8;
    /// A name, with the byte that ends it.
    const NAME: usize = parent::MAX_NAME / 8 + 1;

    let exports = manifest_of(planned.program).get_exports();
    let exports = exports.map_or(0, |exports| exports.len() as usize);
    let entries = exports + planned.routes.len();
    FIXED + bootstrap.len().div_ceil(8) + NAME + entries * (EACH + 2 * NAME)
}

/// Fill in `component` for `planned[index]`: its limits and exports are what
/// its manifest declares, its imports what the plan binds them to. Fails if
/// the manifest can't be read.
fn describe(
    mut component: component::Builder,
    planned: &[Planned],
    index: usize,
    bootstrap: &[u8],
) -> capnp::Result<()> {
    let this = &planned[index];
    let manifest = manifest_of(this.program);

    component.set_name(this.name.as_str());
    component.set_program(this.program.get_hash()?);
    component.set_bootstrap(bootstrap);
    component.set_on_end(this.on_end);
    component.set_limits(manifest.get_limits()?)?;
    component.set_takes_channels(manifest.get_takes_channels());

    let declared = manifest.get_exports()?;
    let mut exports = component.reborrow().init_exports(declared.len());
    for (i, export) in declared.iter().enumerate() {
        let mut entry = exports.reborrow().get(i as u32);
        entry.set_name(export.get_name()?);
        entry.set_interface(export.get_interface());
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
    let mut set_client = |component: &str, name: &str, interface: u64| {
        let mut client = entry.reborrow().init_client();
        client.set_component(component);
        client.set_name(name);
        client.set_interface(interface);
    };

    match route {
        Route::Export {
            provider,
            name,
            interface,
        } => set_client(&planned[*provider].name, name, *interface),

        Route::External {
            component,
            name,
            interface,
        } => set_client(component, name, *interface),

        Route::Serve => entry.set_serve(()),
        Route::Passed(index) => entry.set_passed(*index),
        Route::Held(name) => entry.init_held().set_name(name.as_str()),
        Route::Supervisor => entry.set_supervisor(()),
        Route::None => unreachable!("not an import"),
    }
}

/// Start everything added to the composition. Panics if that fails: used
/// only for the boot request.
pub fn enact(compositions: usize) {
    let enact = methods::compositions::ENACT;
    let reply = endpoint::call(compositions, enact, &[], &[], &mut []).expect("resolver: enact");
    assert_eq!(reply.info.label(), OK, "resolver: enacting failed");
}
