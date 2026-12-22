//! Serving the Supervisor interface (`Supervisor` and `Instance` in
//! `interfaces/system/supervisor.capnp`): compositions started at runtime,
//! for a caller that pays for them. Calls arrive as `interfaces/README.md`
//! describes.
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

use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::supervisor::start_params;
use sap_interfaces::supervisor_capnp::{Status, component};
use sap_interfaces::{methods, words};
use sap_rt::endpoint::Give;

use crate::compose::Scope;
use crate::composed::answer_wait;
use crate::instance::End;
use crate::message::text;
use crate::objects::drop_original;
use crate::supervisor::{Answer, StartError, Supervisor};

impl Supervisor {
    /// Handle a call on the Supervisor interface from instance `caller`,
    /// with `caps` capabilities in the receive window.
    pub fn serve_api(
        &mut self,
        caller: usize,
        label: usize,
        words: &[usize],
        caps: usize,
    ) -> Answer {
        let result = match label {
            methods::supervisor::START => {
                let segment = [words::bytes(words)];
                let message = words::reader(&segment);
                let component = message
                    .get_root::<start_params::Reader>()
                    .and_then(|params| params.get_component());
                match component {
                    Ok(component) => self.start_for(caller, component, caps),
                    Err(_) => Err(StartError::BadComponent),
                }
            }

            methods::supervisor::COMPOSE => self.compose_for(caller, caps),
            _ => Err(StartError::BadComponent),
        };
        result.unwrap_or_else(|error| Answer::status(error.into()))
    }

    /// `Supervisor.compose`: an empty composition for instance `caller`,
    /// which gets a capability to add to it and the handle to it.
    fn compose_for(&mut self, caller: usize, caps: usize) -> Result<Answer, StartError> {
        let c = self.new_composed(caller, caps, true)?;
        let composed = self.composed(c);
        let give = vec![
            Give::copy(composed.compositions),
            Give::copy(composed.handle),
        ];
        Ok(Answer::Reply(Status::Ok as usize, Vec::new(), give))
    }

    /// `Supervisor.start`: a composition of `component` alone, started at
    /// once. Instance `caller` gets the handle to it, and a capability to
    /// call each of its exports, badged for the caller.
    fn start_for(
        &mut self,
        caller: usize,
        component: component::Reader,
        caps: usize,
    ) -> Result<Answer, StartError> {
        let c = self.new_composed(caller, caps, false)?;
        let scope = Scope::Composed(c);
        let started = self
            .add(scope, component)
            .and_then(|()| self.enact_pending(scope));
        if let Err(error) = started {
            self.end_composed(c, End::Stopped, false);
            return Err(error);
        }

        let composed = self.composed(c);
        let member = composed.member(text(component.get_name())?);
        let caller_name = composed.caller_name.clone();
        let mut give = vec![Give::copy(composed.handle)];
        for export in component.get_exports()? {
            let export = self
                .export(&member, text(export.get_name())?)
                .ok_or(StartError::BadComponent)?;
            let (cap, client) = match self.client_cap(export, &caller_name) {
                Ok(made) => made,
                Err(error) => {
                    self.end_composed(c, End::Stopped, false);
                    return Err(error);
                }
            };
            self.clients.push(client);
            self.composed_mut(c).callers_caps.push(cap);
            give.push(Give::copy(cap));
        }
        Ok(Answer::Reply(Status::Ok as usize, Vec::new(), give))
    }

    /// Handle a call on the handle to composition `c` (the `Instance`
    /// interface). `reply` is the reply object it came with: a `wait` keeps
    /// it until the composition ends.
    pub fn serve_handle(&mut self, c: usize, label: usize, reply: usize) -> Answer {
        match label {
            methods::instance::WAIT => {
                let composed = self.composed_mut(c);
                if composed.waiter.is_some() {
                    return Answer::status(Status::BadRequest);
                }
                let Some(end) = composed.ended else {
                    composed.waiter = Some(reply);
                    return Answer::Later;
                };

                // Answered: the handle stops working.
                answer_wait(reply, end);
                drop_original(composed.handle);
                self.composed[c] = None;
                Answer::Nothing
            }

            methods::instance::STOP => {
                self.end_composed(c, End::Stopped, true);
                Answer::status(Status::Ok)
            }

            _ => Answer::status(Status::BadRequest),
        }
    }
}
