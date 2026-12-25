//! Ending a composition in good order (`Instance.finish` in
//! `interfaces/system/supervisor.capnp`; `crate::power` for the supervisor's own), so that
//! its members can save what they want to keep, and still have the servers they use for
//! that.
//!
//! A member that says it can finish (`Component.finishes`) is asked to, by a signal, and
//! ends by itself, however long that takes; any other is stopped. A member is asked only
//! once those that have capabilities to its exports have ended: a store after the programs
//! that save to it. Of members that use each other in a circle, the first one added is
//! asked, which still has the others. The supervisor waits for none of them: each one's end
//! (`Supervisor::end_instance`) is what goes on with the next.
//!
//! What a member started itself is its own to finish before it exits, and is stopped then.

use alloc::vec::Vec;

use sap_channel::signal;
use sap_rt::abi::rights;
use sap_rt::notification;

use crate::compose::Scope;
use crate::instance::{End, Instance, LOADER};
use crate::objects::{drop_original, slot};
use crate::supervisor::{StartError, Supervisor};

impl Supervisor {
    /// Have the composition `scope`, which exists, end in good order. Nothing can be added
    /// to it any more, and what was added and not started never is. When its own has ended,
    /// the supervisor exits.
    pub fn finish(&mut self, scope: Scope) {
        match scope {
            Scope::Root => {
                self.is_finishing = true;
                self.pending.clear();
            }
            Scope::Composed(c) => {
                let composed = self.composed_mut(c);
                if composed.ended.is_some() || composed.is_finishing {
                    return;
                }
                composed.is_finishing = true;
                composed.pending.clear();
                let compositions = core::mem::take(&mut composed.compositions);
                if compositions != 0 {
                    drop_original(compositions);
                }
            }
        }
        self.ask_next(scope);
    }

    /// Whether `scope` is ending in good order, and hasn't ended.
    fn is_finishing(&self, scope: Scope) -> bool {
        match scope {
            Scope::Root => self.is_finishing,
            Scope::Composed(c) => {
                let composed = self.composed[c].as_ref();
                composed.is_some_and(|c| c.is_finishing && c.ended.is_none())
            }
        }
    }

    /// If the composition `scope` is finishing, ask those members to that no other one
    /// needs any more. It has ended if there are none left.
    pub fn ask_next(&mut self, scope: Scope) {
        while self.is_finishing(scope) {
            let members = self.members_running(scope);
            if members.is_empty() {
                match scope {
                    Scope::Root => self.exit(),
                    Scope::Composed(c) => self.end_composed(c, End::Stopped, true),
                }
                return;
            }

            let is_asked = |&index: &usize| self.instance(index).is_asked;
            let (asked, others): (Vec<usize>, Vec<usize>) =
                members.iter().copied().partition(is_asked);
            let is_free = |&index: &usize| !self.is_needed(index, &members);
            let mut next: Vec<usize> = others.iter().copied().filter(is_free).collect();
            if next.is_empty() && asked.is_empty() {
                // They need each other.
                next = others[..1].to_vec();
            }

            // One that is stopped may have been the last to need another.
            let mut is_any_stopped = false;
            for index in next {
                if !self.ask(index) {
                    self.remove(index, End::Stopped);
                    is_any_stopped = true;
                }
            }
            if !is_any_stopped {
                return;
            }
        }
    }

    /// The indices of the instances that are members of the composition `scope`. The loader
    /// isn't one: others may start something to the end.
    fn members_running(&self, scope: Scope) -> Vec<usize> {
        let instances = self.instances.iter().enumerate();
        let is_member = |instance: &Instance| Scope::of(instance) == scope;
        instances
            .filter(|&(index, _)| index != LOADER)
            .filter(|(_, instance)| instance.as_ref().is_some_and(is_member))
            .map(|(index, _)| index)
            .collect()
    }

    /// Whether another one of the instances `members` has a capability to an export of
    /// instance `index`.
    fn is_needed(&self, index: usize, members: &[usize]) -> bool {
        let server = &self.instance(index).name;
        members
            .iter()
            .filter(|&&member| member != index)
            .any(|&member| self.is_client_of(&self.instance(member).name, server))
    }

    /// Ask instance `index` to finish: whether it will. One that doesn't run, now or yet,
    /// has nothing to save.
    fn ask(&mut self, index: usize) -> bool {
        let instance = self.instances[index].as_mut();
        let instance = instance.expect("supervisor: a member");
        instance.is_asked = true;
        let finishes = instance
            .component
            .read(|component| Ok(component.get_finishes()));
        let is_there = instance.parts.is_some();
        is_there && finishes == Ok(true) && self.signal_finish(index).is_ok()
    }

    /// Signal instance `index` that it is to finish. The signal stays there until the
    /// program looks.
    fn signal_finish(&mut self, index: usize) -> Result<(), StartError> {
        let notification = self.notification_of(index)?;
        let signal = slot(self.outgoing);
        let minted = signal.mint_from(slot(notification), rights::WRITE, signal::FINISH);
        minted.map_err(|_| StartError::Full)?;
        let signalled = notification::signal(self.outgoing);
        let _ = signal.delete();
        signalled.map_err(|_| StartError::Full)
    }
}
