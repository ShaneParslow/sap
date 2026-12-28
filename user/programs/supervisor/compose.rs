//! Serving `Compositions` (`interfaces/system/supervisor.capnp`):
//! components joining a composition at runtime. Each `add` checks the
//! component, makes its exports and keeps it; `enact` starts what was
//! added, in order.
//!
//! The supervisor's own composition (`Scope::Root`) is the resolver's to add
//! to at boot: a route to what the supervisor holds, the Supervisor
//! interface or the end `endComposition` needs a grant from the supervisor's
//! own configuration (`Supervisor::grant`). A runtime composition
//! (`Scope::Composed`, `crate::composed`) has its caller's authority
//! instead.

use alloc::string::String;

use sap_interfaces::rpc;
use sap_interfaces::supervisor_capnp::compositions::{
    add_params, add_results, enact_params, enact_results,
};
use sap_interfaces::supervisor_capnp::{OnEnd, component, export_ref, route};
use sap_rpc::{Exception, Gives, Request};
use sap_rt::abi::message::MAX_EXTRA_CAPS;

use crate::exports::ExportId;
use crate::instance::Instance;
use crate::launch::routes;
use crate::memory::Memory;
use crate::message::{Kept, text};
use crate::objects::{free_place, new_badged};
use crate::supervisor::{CLIENT_RIGHTS, COMPOSITIONS_BADGE, StartError, Supervisor};

/// Check that `component` is no longer than the message it came in, which has `length`
/// words: one that measures more is described by pointers that lead to the same place,
/// and would take more memory to keep than it took to ask.
fn check_length(component: component::Reader, length: usize) -> Result<(), StartError> {
    let words = component.total_size()?.word_count as usize;
    if words > length {
        return Err(StartError::BadComponent);
    }
    Ok(())
}

/// Which composition: the supervisor's own, or a runtime one, by index.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Root,
    Composed(usize),
}

impl Scope {
    /// The one that `instance` is a member of.
    pub fn of(instance: &Instance) -> Scope {
        instance.composed.map_or(Scope::Root, Scope::Composed)
    }
}

/// The `Compositions` of `scope`, for one call.
pub struct Adds<'a> {
    pub supervisor: &'a mut Supervisor,
    pub scope: Scope,
}

impl rpc::compositions::Server for Adds<'_> {
    fn add(
        &mut self,
        request: &Request<'_>,
        params: add_params::Reader<'_>,
        _: add_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let component = params.get_component()?;
        self.supervisor
            .add(self.scope, component, request.length())?;
        Ok(())
    }

    fn enact(
        &mut self,
        _: &Request<'_>,
        _: enact_params::Reader<'_>,
        _: enact_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.supervisor.enact_pending(self.scope)?;
        Ok(())
    }
}

impl Supervisor {
    /// A capability to the supervisor's own `Compositions`, to
    /// hold for the resolver.
    pub fn compositions(&self) -> Result<usize, StartError> {
        new_badged(self.endpoint, CLIENT_RIGHTS, COMPOSITIONS_BADGE)
    }

    /// Add `component`, which came in a message of `length` words, to `scope`, unstarted:
    /// check it against what the composition may have, make its exports and keep it for
    /// `enact`.
    pub fn add(
        &mut self,
        scope: Scope,
        component: component::Reader,
        length: usize,
    ) -> Result<(), StartError> {
        let short_name = text(component.get_name())?;
        let name = self.full_name(scope, short_name);
        if short_name.contains('/') || self.is_name_taken(&name) {
            return Err(StartError::BadComponent);
        }

        check_length(component, length)?;
        self.check_end_and_limits(scope, &name, component)?;
        for route in routes(component)? {
            if !self.may_route(scope, &name, component, route)? {
                return Err(StartError::BadComponent);
            }
        }

        let kept = Kept::new(component)?;
        match scope {
            Scope::Root => {
                self.add_own(component)?;
                self.pending.push(kept);
            }

            Scope::Composed(c) => {
                // A member from here on, so that what is made for it goes
                // with the composition, even if not all of it can be made.
                self.composed_mut(c).members.push(name.clone());
                let payer = self.instance(self.composed(c).caller).memory.control;
                self.new_overhead(&name, component, Some(payer))?;
                self.make_exports(&name, component)?;
                self.composed_mut(c).pending.push(kept);
            }
        }
        Ok(())
    }

    /// The full name of the component `name` of `scope`.
    fn full_name(&self, scope: Scope, name: &str) -> String {
        match scope {
            Scope::Root => name.into(),
            Scope::Composed(c) => self.composed(c).member(name),
        }
    }

    /// Whether `name` is taken: by an instance, or by a component added and
    /// not started yet.
    fn is_name_taken(&self, name: &str) -> bool {
        let running = self.instances.iter().flatten().any(|i| i.name == name);

        let is_named = |kept: &Kept| {
            kept.read(|component| Ok(text(component.get_name())? == name))
                .unwrap_or(false)
        };
        let pending = self.pending.iter().any(is_named);

        let mut composed = self.composed.iter().flatten();
        let member = composed.any(|c| c.ended.is_none() && c.members.iter().any(|m| m == name));

        running || pending || member
    }

    /// Check that `component`, `name` in full, may end, run and be paid for as it
    /// says, in `scope`.
    fn check_end_and_limits(
        &self,
        scope: Scope,
        name: &str,
        component: component::Reader,
    ) -> Result<(), StartError> {
        let allowed = match scope {
            // Its end would be the supervisor's.
            Scope::Root => {
                let ends_composition = component.get_on_end()? == OnEnd::EndComposition;
                !ends_composition || self.is_granted(name, "endComposition")
            }

            // The caller gets a capability to each export of a component it
            // starts, in one message with the handle. Memory comes from the
            // caller's account, and priorities go up to its highest.
            Scope::Composed(c) => {
                component.get_on_end()?;
                component.get_limits()?.get_memory()?;
                (component.get_exports()?.len() as usize) < MAX_EXTRA_CAPS
                    && self.has_priorities_of(self.composed(c).caller, component)?
            }
        };
        allowed.then_some(()).ok_or(StartError::BadComponent)
    }

    /// Whether instance `caller` may start `component` with the priorities that this asks
    /// for: neither is above the highest of its own.
    fn has_priorities_of(
        &self,
        caller: usize,
        component: component::Reader,
    ) -> Result<bool, StartError> {
        let highest = self
            .instance(caller)
            .component
            .read(|caller| Ok::<_, StartError>(caller.get_limits()?.get_max_priority()))?;
        let limits = component.get_limits()?;
        Ok(limits.get_priority() <= highest && limits.get_max_priority() <= highest)
    }

    /// Whether `component`, `name` in full, may have the import `route`, in
    /// `scope`.
    fn may_route(
        &self,
        scope: Scope,
        name: &str,
        component: component::Reader,
        route: route::Reader,
    ) -> Result<bool, StartError> {
        Ok(match (scope, route.which()?) {
            // What the supervisor holds: granted, copied, and only for its
            // own composition.
            (Scope::Root, route::Held(held)) => {
                let held = held?;
                let what = text(held.get_name())?;
                let exists = self.held(what).is_some();
                !held.get_move() && exists && self.is_granted(name, what)
            }
            (Scope::Composed(_), route::Held(_)) => false,

            (Scope::Root, route::Supervisor(())) => self.is_granted(name, "supervisor"),
            (Scope::Composed(_), route::Supervisor(())) => true,

            // An export, maybe of a component added later: found when it
            // starts, or, in a runtime composition, before anything starts
            // (`clients_resolve`).
            (_, route::Client(_)) => true,

            // Its own endpoint, which it has if it has exports.
            (_, route::Serve(())) => !component.get_exports()?.is_empty(),

            // What the caller passed.
            (Scope::Root, route::Passed(_)) => false,
            (Scope::Composed(c), route::Passed(index)) => {
                (index as usize) < self.composed(c).passed.len()
            }
        })
    }

    /// Whether the supervisor's configuration grants `component` a route to
    /// `what`.
    fn is_granted(&self, component: &str, what: &str) -> bool {
        self.grants
            .iter()
            .any(|(to, granted)| to == component && granted == what)
    }

    /// Start everything added to `scope` since its last `enact`, in order.
    /// In a runtime composition, every member's client routes must resolve
    /// first: otherwise nothing starts.
    pub fn enact_pending(&mut self, scope: Scope) -> Result<(), StartError> {
        let pending = match scope {
            Scope::Root => core::mem::take(&mut self.pending),

            Scope::Composed(c) => {
                for kept in &self.composed(c).pending {
                    if !kept.read(|component| self.clients_resolve(c, component))? {
                        return Err(StartError::BadComponent);
                    }
                }
                core::mem::take(&mut self.composed_mut(c).pending)
            }
        };

        for kept in &pending {
            kept.read(|component| match scope {
                Scope::Root => self.start(component),
                Scope::Composed(c) => self.start_member(c, component),
            })?;
        }
        Ok(())
    }

    /// Start `component`, a member of runtime composition `c`, in a child of
    /// its caller's account.
    fn start_member(&mut self, c: usize, component: component::Reader) -> Result<(), StartError> {
        let name = self.composed(c).member(text(component.get_name())?);
        let index = free_place(&mut self.instances);
        let caller = self.instance(self.composed(c).caller);
        let memory = Memory::new(caller.memory.account, component.get_limits()?)?;
        self.create(index, name, component, memory, Some(c))
    }

    /// Whether every client route of `component`, a member of composition
    /// `c`, names a member's export or one the caller imports itself.
    fn clients_resolve(&self, c: usize, component: component::Reader) -> Result<bool, StartError> {
        for route in routes(component)? {
            if let Ok(route::Client(export)) = route.which() {
                let export = export?;
                let component = text(export.get_component())?;
                let name = text(export.get_name())?;
                if self.member_export(c, component, name).is_none()
                    && !self.caller_imports(c, export)?
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Export `name` of member `component` of composition `c`.
    pub fn member_export(&self, c: usize, component: &str, name: &str) -> Option<ExportId> {
        let composed = self.composed[c].as_ref()?;
        self.export(&composed.member(component), name)
    }

    /// Whether the caller of composition `c` imports the export that `wanted` names itself,
    /// and the same part of it, so its members may too.
    pub fn caller_imports(&self, c: usize, wanted: export_ref::Reader) -> Result<bool, StartError> {
        let component = text(wanted.get_component())?;
        let name = text(wanted.get_name())?;
        let caller = self.instance(self.composed(c).caller);
        caller.component.read(|caller| {
            let is_it = |route: route::Reader| match route.which() {
                Ok(route::Client(Ok(export))) => {
                    text(export.get_component()) == Ok(component)
                        && text(export.get_name()) == Ok(name)
                        && export.get_part() == wanted.get_part()
                }
                _ => false,
            };
            Ok(caller.get_imports()?.iter().any(is_it))
        })
    }
}
