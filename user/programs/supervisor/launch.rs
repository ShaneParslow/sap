//! Launching: finding what a component is given, and having the loader make it run
//! (`crate::loads`). Every import its description routes is found first, among what the
//! supervisor holds, the exports and what a caller passed. Then its capabilities go into
//! a CNode, for the loader to take from.

use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::{component, export_ref, held, route};
use sap_rt::abi::rights;

use crate::exports::ExportId;
use crate::instance::Instance;
use crate::message::text;
use crate::objects::{drop_slot, slot};
use crate::overhead::Given;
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

impl Supervisor {
    /// Have the loader make a process of `component` run for `instance`, in its memory:
    /// the number of the load. Of what is made, the caller clears what is left if it
    /// fails.
    pub fn launch(
        &mut self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<u64, StartError> {
        const HASH: usize = 32;
        /// As many words of parameters as fit in the message to the loader.
        const PARAMETERS: u64 = 32;
        let parameters = component.get_parameters().target_size()?;
        if component.get_program()?.len() != HASH || parameters.word_count > PARAMETERS {
            return Err(StartError::BadComponent);
        }

        // Find every import before making anything.
        let sources = self.find_imports(component, instance)?;
        let given = self.overhead(&instance.name)?.given;
        self.give(&given, sources, instance)?;
        self.add_load(&instance.name, given)
    }

    /// Put the capabilities of `instance` into `given`, in the order that the loader
    /// takes them (`Run.capabilities`): its parent, its account, then what `sources` says.
    fn give(
        &mut self,
        given: &Given,
        sources: Vec<Source>,
        instance: &Instance,
    ) -> Result<(), StartError> {
        let own = [instance.parent_cap, instance.memory.account].map(Source::Copy);
        let failed = |_| StartError::BadComponent;
        for (index, source) in own.into_iter().chain(sources).enumerate() {
            let to = given.slot(index);
            match source {
                Source::Copy(cap) => to.copy_from(slot(cap), rights::ALL).map_err(failed)?,

                Source::Move(cap) => {
                    to.move_from(slot(cap)).map_err(failed)?;
                    self.held.retain(|&(_, held)| held != cap);
                    drop_slot(cap);
                }

                Source::Client(export) => {
                    let (cap, client) = self.client_cap(export, &instance.name)?;
                    self.clients.push(client);
                    let moved = to.move_from(slot(cap));
                    drop_slot(cap);
                    moved.map_err(failed)?;
                }
            }
        }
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
}
