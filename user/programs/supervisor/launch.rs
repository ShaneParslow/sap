//! Launching: building a process for an instance and starting it. Every
//! import its component's description routes is found first, among what the
//! supervisor holds, the exports and what a caller passed; then the loader
//! (`sap_loader`) builds the process from the instance's memory.

use alloc::vec::Vec;
use core::ops::Range;

use sap_interfaces::component_capnp::limits;
use sap_interfaces::supervisor_capnp::{component, export_ref, held, route};
use sap_loader::{self as loader, Give, Launch, Parent, Slots};
use sap_rt::abi::{error, rights};
use sap_rt::{println, slots, tcb};

use crate::exports::{Client, ExportId};
use crate::instance::Instance;
use crate::message::text;
use crate::objects::{drop_slot, slot};
use crate::programs::Hash;
use crate::supervisor::{StartError, Supervisor};

/// Where a capability for one import comes from.
enum Source {
    /// One the supervisor holds, moved: it gives its own up.
    Move(usize),
    /// One the supervisor has, copied with all its rights.
    Copy(usize),
    /// A capability to call this export, made for the instance.
    Client(ExportId),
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

impl Imports {
    /// Delete what is left in the supervisor's slots of the capabilities made
    /// for the process.
    fn drop_clients(&self) {
        for &(cap, _) in &self.clients {
            drop_slot(cap);
        }
    }
}

impl Supervisor {
    /// Build and start a process of `component` for `instance`, from its
    /// memory. If it fails, what was built is left in the instance's memory,
    /// for the caller to clear.
    pub fn launch(
        &mut self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<(), StartError> {
        let hash: [u8; 32] = component
            .get_program()?
            .try_into()
            .map_err(|_| StartError::BadComponent)?;
        let image = self
            .programs
            .find(&Hash(hash))
            .ok_or(StartError::NoSuchProgram)?;
        let limits = component.get_limits()?;
        let bootstrap = component.get_bootstrap()?;

        // Find every import before making anything.
        let sources = self.find_imports(component, instance)?;
        instance.memory.allocate_process(limits)?;
        // Where the process's objects are until it is loaded.
        let count = self.overhead(&instance.name)?.most_objects();
        let first = slots::alloc_range(count).ok_or(StartError::Full)?;
        let imports = self.make_imports(sources, &instance.name);
        let imports = imports.inspect_err(|_| slots::free_range(first, count))?;

        // The kernel holds priorities to the supervisor's own maximum.
        let launch = Launch {
            priority: limits.get_priority() as usize,
            max_priority: limits.get_max_priority() as usize,
            cnode_radix: limits.get_cnode_bits() as usize,
            stack_pages: limits.get_stack_pages() as usize,
            spare_bits: None,
            parent_endpoint: Some(instance.parent_cap),
            account: Some(instance.memory.account),
            imports: &imports.caps,
            bootstrap,
        };
        let parent = Parent {
            untyped: instance.memory.process,
            ..self.parent
        };
        let mut loading = Slots {
            next: first,
            end: first + count,
        };
        let started = loader::load(image, &parent, &mut loading, &launch).and_then(|process| {
            tcb::set_fault_handler(process.tcb, Some(instance.parent_cap))?;
            Ok(process.start()?)
        });
        let kept = self.keep_objects(&instance.name, first..loading.next);
        slots::free_range(first, count);

        // Moved capabilities are gone from what the supervisor holds either
        // way, and the clients' capabilities from the supervisor's slots.
        self.held.retain(|(_, cap)| !imports.moved.contains(cap));
        imports.drop_clients();
        if let Err(error) = &started {
            println!("{} couldn't be loaded: {error:?}", instance.name);
        }
        if started.is_err() || kept.is_err() {
            return Err(StartError::LoadFailed);
        }

        let clients = imports.clients.into_iter().map(|(_, client)| client);
        self.clients.extend(clients);
        report(&instance.name, image, limits);
        Ok(())
    }

    /// Move the capabilities to the objects of `component`'s process out of the
    /// slots it was loaded in, `loaded`, into the CNode its overhead pays for.
    /// They stay there, unused, as the objects go with the last capability to
    /// them. The slots are empty afterwards.
    fn keep_objects(&mut self, component: &str, loaded: Range<usize>) -> Result<(), StartError> {
        let overhead = self.overhead(component)?;
        let mut kept = Ok(());
        for (index, from) in loaded.enumerate() {
            match overhead.process_object(index).move_from(slot(from)) {
                Ok(()) => {}
                // Empty: the loader gave the process that one.
                Err(error) if error.0 == error::FAILED_LOOKUP => {}
                Err(_) => {
                    let _ = slot(from).delete();
                    kept = Err(StartError::LoadFailed);
                }
            }
        }
        kept
    }

    /// Where each import of `component` comes from, for `instance`, in
    /// order.
    fn find_imports(
        &self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<Vec<Source>, StartError> {
        let routes = component.get_imports()?;
        routes
            .iter()
            .map(|route| self.find_import(route, instance))
            .collect()
    }

    /// Where the import `route` describes comes from, for `instance`.
    fn find_import(&self, route: route::Reader, instance: &Instance) -> Result<Source, StartError> {
        match route.which()? {
            route::Held(held) => self.find_held(held?),
            route::Client(export) => self.find_export(export?, instance),

            route::Serve(()) => {
                let own = self.server(&instance.name);
                Ok(Source::Copy(own.ok_or(StartError::BadComponent)?.endpoint))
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

    /// The capability the supervisor holds that `held` names.
    fn find_held(&self, held: held::Reader) -> Result<Source, StartError> {
        let cap = self
            .held(text(held.get_name())?)
            .ok_or(StartError::BadComponent)?;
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
        let served = self.interface_of(export);
        if expected != 0 && served != 0 && expected != served {
            return Err(StartError::BadComponent);
        }
        Ok(Source::Client(export))
    }

    /// The capabilities to give for `sources`, to the instance named `name`,
    /// making those it calls exports with.
    fn make_imports(&mut self, sources: Vec<Source>, name: &str) -> Result<Imports, StartError> {
        const COPY: Give = Give::Copy(rights::ALL);
        let mut imports = Imports {
            caps: Vec::new(),
            moved: Vec::new(),
            clients: Vec::new(),
        };
        for source in sources {
            match source {
                Source::Copy(cap) => imports.caps.push((cap, COPY)),

                Source::Move(cap) => {
                    imports.moved.push(cap);
                    imports.caps.push((cap, Give::Move));
                }

                Source::Client(export) => {
                    let made = self.client_cap(export, name);
                    let (cap, client) = made.inspect_err(|_| imports.drop_clients())?;
                    imports.clients.push((cap, client));
                    imports.caps.push((cap, Give::Move));
                }
            }
        }
        Ok(imports)
    }
}

/// Print that instance `name` started, from `image`, with `limits`.
fn report(name: &str, image: &[u8], limits: limits::Reader) {
    let image = image.len() / 1024;
    let (reservation, limit) = limits.get_memory().map_or((0, 0), |terms| {
        (terms.get_reservation() >> 10, terms.get_limit() >> 10)
    });
    println!(
        "supervisor: started {name} ({image} KiB image; account of {reservation} KiB reserved, \
         {limit} KiB limit)"
    );
}
