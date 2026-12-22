//! Launching: building a process for an instance and starting it. Every
//! import its component's description routes is found first, among what the
//! supervisor holds, the exports and what a caller passed; then the loader
//! (`sap_loader`) builds the process from the instance's memory.

use alloc::vec::Vec;

use sap_interfaces::component_capnp::limits;
use sap_interfaces::supervisor_capnp::{component, export_ref, held, route};
use sap_loader::{self as loader, Give, Launch, Parent, Slots};
use sap_rt::abi::rights;
use sap_rt::{println, tcb};

use super::exports::Client;
use super::instance::Instance;
use super::message::text;
use super::objects::drop_slot;
use super::{OBJECT_SLOTS, StartError, Supervisor};
use crate::pack;

/// Where a capability for one import comes from.
enum Source {
    /// One the supervisor holds, moved: it gives its own up.
    Move(usize),
    /// One the supervisor has, copied with all its rights.
    Copy(usize),
    /// A capability to call this export (by index), made for the instance.
    Client(usize),
    /// Copies of a group the supervisor holds, as imports from here on.
    Group(Vec<usize>),
}

/// The capabilities a process is given.
struct Imports {
    /// Each import, as the loader takes them.
    caps: Vec<(usize, Give)>,
    /// Those moved from what the supervisor holds.
    moved: Vec<usize>,
    /// Those made for the process as a client of exports, by slot.
    clients: Vec<(usize, Client)>,
}

impl Supervisor {
    /// Build and start a process of `component` for `instance`, from its
    /// memory. If it fails, what was built is left in the instance's memory
    /// and object slots, for the caller to clear.
    pub(super) fn launch(
        &mut self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<(), StartError> {
        let hash: [u8; 32] = component
            .get_program()?
            .try_into()
            .map_err(|_| StartError::BadComponent)?;
        let image = pack::find(&pack::Hash(hash)).ok_or(StartError::NoSuchProgram)?;
        let limits = component.get_limits()?;
        let bootstrap = component.get_bootstrap()?;

        // Find every import before making anything; after the memory is
        // taken, nothing fails until the load.
        let sources = self.find_imports(component, instance)?;
        let memory = instance.memory.for_process(limits)?;
        let imports = self.make_imports(sources, &instance.name);

        // The kernel holds priorities to init's own maximum.
        let launch = Launch {
            priority: limits.get_priority() as usize,
            max_priority: limits.get_max_priority() as usize,
            cnode_radix: limits.get_cnode_bits() as usize,
            stack_pages: limits.get_stack_pages() as usize,
            spare_bits: (memory.spare_bits > 0).then_some(memory.spare_bits as usize),
            parent_endpoint: Some(instance.parent_cap),
            account: memory.account,
            imports: &imports.caps,
            bootstrap,
        };
        let parent = Parent {
            untyped: memory.untyped,
            ..self.parent
        };
        let mut slots = Slots {
            next: instance.objects,
            end: instance.objects + OBJECT_SLOTS,
        };
        let started = loader::load(image, &parent, &mut slots, &launch).and_then(|process| {
            tcb::set_fault_handler(process.tcb, Some(instance.parent_cap))?;
            Ok(process.start()?)
        });

        // Moved capabilities are gone from what the supervisor holds either
        // way, and the clients' capabilities from init's slots.
        self.held.retain(|(_, cap)| !imports.moved.contains(cap));
        for &(cap, _) in &imports.clients {
            drop_slot(cap);
        }
        if started.is_err() {
            return Err(StartError::LoadFailed);
        }

        let clients = imports.clients.into_iter().map(|(_, client)| client);
        self.clients.extend(clients);
        report(&instance.name, image, limits);
        Ok(())
    }

    /// Where each import of `component` comes from, for `instance`, in
    /// order.
    fn find_imports(
        &self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<Vec<Source>, StartError> {
        let routes = component.get_imports()?;
        let last = routes.len().wrapping_sub(1) as usize;
        routes
            .iter()
            .enumerate()
            .map(|(index, route)| self.find_import(route, instance, index == last))
            .collect()
    }

    /// Where the import `route` describes comes from, for `instance`;
    /// `is_last` if it is its component's last import.
    fn find_import(
        &self,
        route: route::Reader,
        instance: &Instance,
        is_last: bool,
    ) -> Result<Source, StartError> {
        match route.which()? {
            route::Held(held) => self.find_held(held?, is_last),
            route::Client(export) => self.find_export(export?, instance),

            route::Serve(export) => {
                let export = self
                    .export(&instance.name, text(export)?)
                    .ok_or(StartError::BadComponent)?;
                Ok(Source::Copy(self.exports[export].endpoint))
            }

            route::Passed(index) => {
                let c = instance.composed.ok_or(StartError::BadComponent)?;
                let composed = self.composed[c].as_ref();
                let cap = composed.and_then(|composed| composed.passed.get(index as usize));
                Ok(Source::Copy(*cap.ok_or(StartError::BadComponent)?))
            }

            route::Supervisor(()) => Ok(Source::Copy(instance.api)),
        }
    }

    /// The capability or group the supervisor holds that `held` names. A
    /// group must be the last import, since it is any number of
    /// capabilities, and can't be moved.
    fn find_held(&self, held: held::Reader, is_last: bool) -> Result<Source, StartError> {
        let name = text(held.get_name())?;
        if let Some(group) = self.group(name) {
            if !is_last || held.get_move() {
                return Err(StartError::BadComponent);
            }
            return Ok(Source::Group(group.to_vec()));
        }

        let cap = self.held(name).ok_or(StartError::BadComponent)?;
        Ok(if held.get_move() {
            Source::Move(cap)
        } else {
            Source::Copy(cap)
        })
    }

    /// The export `wanted` names, which must serve the interface the
    /// importer expects. In a runtime composition the name is of another
    /// member's export, or else of one the composition's caller imports
    /// itself.
    fn find_export(
        &self,
        wanted: export_ref::Reader,
        instance: &Instance,
    ) -> Result<Source, StartError> {
        let component = text(wanted.get_component())?;
        let name = text(wanted.get_name())?;
        let export = match instance.composed {
            None => self.export(component, name),
            Some(c) => match self.member_export(c, component, name) {
                Some(export) => Some(export),
                None if self.caller_imports(c, component, name)? => self.export(component, name),
                None => None,
            },
        };
        let export = export.ok_or(StartError::BadComponent)?;

        // 0 on either side is unchecked.
        let expected = wanted.get_interface();
        let served = self.exports[export].interface;
        if expected != 0 && served != 0 && expected != served {
            return Err(StartError::BadComponent);
        }
        Ok(Source::Client(export))
    }

    /// The capabilities to give for `sources`, to the instance named `name`,
    /// making those it calls exports with.
    fn make_imports(&mut self, sources: Vec<Source>, name: &str) -> Imports {
        const COPY: Give = Give::Copy(rights::ALL);
        let mut imports = Imports {
            caps: Vec::new(),
            moved: Vec::new(),
            clients: Vec::new(),
        };
        for source in sources {
            match source {
                Source::Copy(cap) => imports.caps.push((cap, COPY)),
                Source::Group(caps) => imports.caps.extend(caps.iter().map(|&cap| (cap, COPY))),

                Source::Move(cap) => {
                    imports.moved.push(cap);
                    imports.caps.push((cap, Give::Move));
                }

                Source::Client(export) => {
                    let (cap, client) = self.client_cap(export, name);
                    imports.clients.push((cap, client));
                    imports.caps.push((cap, Give::Move));
                }
            }
        }
        imports
    }
}

/// Print that instance `name` started, from `image`, with `limits`.
fn report(name: &str, image: &[u8], limits: limits::Reader) {
    let image = image.len() / 1024;
    match limits.get_memory().which() {
        Ok(limits::memory::Account(Ok(terms))) => println!(
            "init: started {name} ({image} KiB image; account of {} KiB reserved, {} KiB limit)",
            terms.get_reservation() >> 10,
            terms.get_limit() >> 10
        ),
        _ => println!("init: started {name} ({image} KiB image, in untyped memory from the pool)"),
    }
}
