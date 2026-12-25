//! Serving the Supervisor interface (`Supervisor` and `Instance` in
//! `interfaces/system/supervisor.capnp`): compositions started at runtime,
//! for a caller that pays for them.
//!
//! `compose` makes an empty composition (`crate::composed`), which the
//! caller fills through its own `Compositions` capability (`crate::compose`)
//! and starts with `enact`; `start` is a composition of one, started at
//! once. Either way the caller gets an `Instance` handle to the whole
//! composition.
//!
//! A member's routes may be capabilities passed in the call (kept, for
//! restarts), exports the caller imports itself (re-badged for it), its own
//! exports, other members' exports and the Supervisor interface; nothing
//! the supervisor holds. The handle doesn't own the composition: dropping it
//! leaves the composition running (the kernel can't tell the supervisor),
//! but still bounded by its caller's account and lifetime.

use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::instance::{
    finish_params, finish_results, stop_params, stop_results, wait_params, wait_results,
};
use sap_interfaces::supervisor_capnp::supervisor::{
    compose_params, compose_results, start_params, start_results,
};
use sap_interfaces::supervisor_capnp::{cap, component};
use sap_interfaces::{methods, rpc};
use sap_rpc::{Answer, Answered, Exception, Gives, Request};
use sap_rt::endpoint::Give;

use crate::compose::Scope;
use crate::instance::End;
use crate::message::text;
use crate::supervisor::{StartError, Supervisor};

/// The Supervisor interface of instance `caller`, for one call.
pub struct StartsFor<'a> {
    pub supervisor: &'a mut Supervisor,
    pub caller: usize,
}

/// The slots that the capabilities in `list`, of the params of `request`, arrived in.
fn passed(
    request: &Request<'_>,
    list: capnp::struct_list::Reader<'_, cap::Owned>,
) -> Result<Vec<usize>, Exception> {
    let capabilities = request.capabilities();
    let mut slots = Vec::new();
    for cap in list {
        let arrived = cap.capability_slot(&capabilities);
        slots.push(arrived.ok_or_else(|| Exception::failed("a capability that isn't there"))?);
    }
    Ok(slots)
}

impl rpc::supervisor::Server for StartsFor<'_> {
    fn start(
        &mut self,
        request: &Request<'_>,
        params: start_params::Reader<'_>,
        mut results: start_results::Builder<'_>,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let passed = passed(request, params.get_passed()?)?;
        let component = params.get_component()?;
        let supervisor = &mut *self.supervisor;
        let c = supervisor.start_for(self.caller, component, request.length(), &passed)?;

        let composed = supervisor.composed(c);
        results.give_instance(gives, Give::copy(composed.handle));
        let mut exports = results.init_exports(composed.callers_caps.len() as u32);
        for (i, &cap) in composed.callers_caps.iter().enumerate() {
            let mut export = exports.reborrow().get(i as u32);
            export.give_capability(gives, Give::copy(cap));
        }
        Ok(())
    }

    fn compose(
        &mut self,
        request: &Request<'_>,
        params: compose_params::Reader<'_>,
        mut results: compose_results::Builder<'_>,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let passed = passed(request, params.get_passed()?)?;
        let c = self.supervisor.new_composed(self.caller, &passed, true)?;

        let composed = self.supervisor.composed(c);
        results.give_compositions(gives, Give::copy(composed.compositions));
        results.give_instance(gives, Give::copy(composed.handle));
        Ok(())
    }
}

/// The handle to composition `composed` (the `Instance` interface), for one call.
pub struct Handle<'a> {
    pub supervisor: &'a mut Supervisor,
    pub composed: usize,
}

impl Handle<'_> {
    pub fn serve(mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let method = request.method;
        let is_wait = method.interface == rpc::instance::INTERFACE
            && usize::from(method.ordinal) == methods::instance::WAIT;
        if is_wait && self.supervisor.ended(self.composed).is_none() {
            return self.postpone(request, answer);
        }
        rpc::instance::serve(&mut self, request, answer)
    }

    /// Have `request`, a `wait`, answered when the composition ends.
    fn postpone(self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let composed = self.supervisor.composed_mut(self.composed);
        if composed.waiter.is_some() {
            return answer.exception(&Exception::failed("another call waits for it already"));
        }
        match request.postpone() {
            Some(postponed) => {
                composed.waiter = Some(postponed);
                answer.postponed()
            }
            None => answer.exception(&Exception::failed("a wait that nobody waits for")),
        }
    }
}

impl rpc::instance::Server for Handle<'_> {
    /// How it ended: it has. The handle stops working.
    fn wait(
        &mut self,
        _: &Request<'_>,
        _: wait_params::Reader<'_>,
        results: wait_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let composed = self.supervisor.composed[self.composed].take();
        if let Some(composed) = composed {
            let ended = composed.ended.unwrap_or(End::Stopped);
            ended.write(results.init_end());
            composed.forget();
        }
        Ok(())
    }

    fn stop(
        &mut self,
        _: &Request<'_>,
        _: stop_params::Reader<'_>,
        _: stop_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.supervisor
            .end_composed(self.composed, End::Stopped, true);
        Ok(())
    }

    fn finish(
        &mut self,
        _: &Request<'_>,
        _: finish_params::Reader<'_>,
        _: finish_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.supervisor.finish(Scope::Composed(self.composed));
        Ok(())
    }
}

impl Supervisor {
    /// A composition of `component` alone, which came in a message of `length` words,
    /// started at once: its index. Instance `caller` is to get the handle to it, and
    /// the capabilities to each of its exports, badged for the caller, that are in
    /// `Composed::callers_caps`.
    fn start_for(
        &mut self,
        caller: usize,
        component: component::Reader,
        length: usize,
        passed: &[usize],
    ) -> Result<usize, StartError> {
        let c = self.new_composed(caller, passed, false)?;
        let scope = Scope::Composed(c);
        let started = self
            .add(scope, component, length)
            .and_then(|()| self.enact_pending(scope))
            .and_then(|()| self.make_callers_caps(c, component));
        if let Err(error) = started {
            self.end_composed(c, End::Stopped, false);
            return Err(error);
        }
        Ok(c)
    }

    /// Make the capabilities of composition `c`'s caller to the exports of its member
    /// `component`.
    fn make_callers_caps(
        &mut self,
        c: usize,
        component: component::Reader,
    ) -> Result<(), StartError> {
        let composed = self.composed(c);
        let member = composed.member(text(component.get_name())?);
        let caller_name = composed.caller_name.clone();
        for export in component.get_exports()? {
            let export = self
                .export(&member, text(export.get_name())?)
                .ok_or(StartError::BadComponent)?;
            let (cap, client) = self.client_cap(export, 0, &caller_name)?;
            self.clients.push(client);
            self.composed_mut(c).callers_caps.push(cap);
        }
        Ok(())
    }
}
