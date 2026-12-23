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

use sap_interfaces::supervisor_capnp::compositions::add_params;
use sap_interfaces::supervisor_capnp::{OnEnd, Status, component, route};
use sap_interfaces::{methods, words};
use sap_rt::abi::message::{MAX_EXTRA_CAPS, MAX_MESSAGE_LENGTH};
use sap_rt::abi::rights;

use crate::memory::Memory;
use crate::message::{Kept, text};
use crate::objects::new_badged;
use crate::supervisor::{
    Answer, CLIENT_RIGHTS, COMPOSITIONS_BADGE, MAX_MEMBERS, StartError, Supervisor,
};

/// Which composition: the supervisor's own, or a runtime one, by index.
#[derive(Clone, Copy)]
pub enum Scope {
    Root,
    Composed(usize),
}

impl Supervisor {
    /// A capability to the supervisor's own `Compositions`, to
    /// hold for the resolver.
    pub fn compositions(&self) -> Result<usize, StartError> {
        let rights = CLIENT_RIGHTS & !rights::GRANT;
        new_badged(self.endpoint, rights, COMPOSITIONS_BADGE)
    }

    /// Handle a call on the `Compositions` of `scope`.
    pub fn serve_compositions(&mut self, scope: Scope, label: usize, words: &[usize]) -> Answer {
        let result = match label {
            methods::compositions::ADD => {
                let segment = [words::bytes(words)];
                let message = words::reader(&segment);
                let component = message
                    .get_root::<add_params::Reader>()
                    .and_then(|params| params.get_component());
                match component {
                    Ok(component) => self.add(scope, component),
                    Err(_) => Err(StartError::BadComponent),
                }
            }

            methods::compositions::ENACT => self.enact_pending(scope),
            _ => Err(StartError::BadComponent),
        };
        Answer::status(result.map_or_else(Status::from, |()| Status::Ok))
    }

    /// Add `component` to `scope`, unstarted: check it against what the
    /// composition may have, make its exports and keep it for `enact`.
    pub fn add(&mut self, scope: Scope, component: component::Reader) -> Result<(), StartError> {
        let short_name = text(component.get_name())?;
        let name = self.full_name(scope, short_name);
        if short_name.contains('/') || self.is_name_taken(&name) {
            return Err(StartError::BadComponent);
        }

        self.check_room(scope, component)?;
        self.check_end_and_memory(scope, &name, component)?;
        for route in component.get_imports()? {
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

    /// Check that the supervisor has room to keep `component`, to be added to
    /// `scope`: it pays for that itself.
    fn check_room(&self, scope: Scope, component: component::Reader) -> Result<(), StartError> {
        // As the message it came in is no longer than this, one that measures
        // more is described by pointers that lead to the same place.
        let words = component.total_size()?.word_count as usize;
        if words > MAX_MESSAGE_LENGTH {
            return Err(StartError::BadComponent);
        }

        let composed = self.composed.iter().flatten();
        let members: usize = composed.map(|c| c.members.len()).sum();
        let is_full = matches!(scope, Scope::Composed(_)) && members >= MAX_MEMBERS;
        if is_full {
            Err(StartError::Full)
        } else {
            Ok(())
        }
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

    /// Check that `component`, `name` in full, may end and be paid for as it
    /// says, in `scope`.
    fn check_end_and_memory(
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
            // caller's account.
            Scope::Composed(_) => {
                component.get_on_end()?;
                component.get_limits()?.get_memory()?;
                (component.get_exports()?.len() as usize) < MAX_EXTRA_CAPS
            }
        };
        allowed.then_some(()).ok_or(StartError::BadComponent)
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

            // Its own export: in the supervisor's own composition, checked
            // when it starts.
            (Scope::Root, route::Serve(_)) => true,
            (Scope::Composed(_), route::Serve(export)) => {
                let export = text(export)?;
                let mut exports = component.get_exports()?.iter();
                exports.any(|declared| text(declared.get_name()) == Ok(export))
            }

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
        let index = self.free_instance()?;
        let caller = self.instance(self.composed(c).caller);
        let memory = Memory::new(caller.memory.account, component.get_limits()?)?;
        self.create(index, name, component, memory, Some(c))
    }

    /// Whether every client route of `component`, a member of composition
    /// `c`, names a member's export or one the caller imports itself.
    fn clients_resolve(&self, c: usize, component: component::Reader) -> Result<bool, StartError> {
        for route in component.get_imports()? {
            if let Ok(route::Client(export)) = route.which() {
                let export = export?;
                let component = text(export.get_component())?;
                let name = text(export.get_name())?;
                if self.member_export(c, component, name).is_none()
                    && !self.caller_imports(c, component, name)?
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The index of export `name` of member `component` of composition `c`.
    pub fn member_export(&self, c: usize, component: &str, name: &str) -> Option<usize> {
        let composed = self.composed[c].as_ref()?;
        self.export(&composed.member(component), name)
    }

    /// Whether the caller of composition `c` imports export `name` of
    /// `component` itself, so its members may too.
    pub fn caller_imports(
        &self,
        c: usize,
        component: &str,
        name: &str,
    ) -> Result<bool, StartError> {
        let caller = self.instance(self.composed(c).caller);
        caller.component.read(|caller| {
            let is_it = |route: route::Reader| match route.which() {
                Ok(route::Client(Ok(export))) => {
                    text(export.get_component()) == Ok(component)
                        && text(export.get_name()) == Ok(name)
                }
                _ => false,
            };
            Ok(caller.get_imports()?.iter().any(is_it))
        })
    }
}
