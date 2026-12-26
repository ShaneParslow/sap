//! Runtime compositions: compositions a running component started, through
//! the Supervisor interface (`crate::api`), and pays for. This file has what
//! the supervisor keeps for one, and its beginning and end; its members are
//! added and started through `crate::compose`.
//!
//! A member is named after the caller ("check/helper"). Its memory is a child
//! of the caller's account, which also pays for its overhead and for what the
//! supervisor writes down about the composition (`crate::overhead`), so a caller can
//! spend only its own memory. The supervisor uses the account it made for the
//! caller, not one passed to it: it can't tell what a capability that isn't its own
//! leads to, and a call on it might never be answered. A composition ends with its
//! caller.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::instance::wait_results;
use sap_rpc::{Postponed, RETURN_WORDS};

use crate::instance::End;
use crate::message::Kept;
use crate::objects::{drop_original, drop_slot, free_place, new_badged, new_slot, slot};
use crate::overhead::Records;
use crate::supervisor::{CLIENT_RIGHTS, COMPOSED_BADGE, HANDLE_BADGE, StartError, Supervisor};

/// A composition started at runtime for a caller. Capabilities are named by
/// their slots.
pub struct Composed {
    /// The index of the instance that made it, and its name, which its
    /// members' names start with.
    pub caller: usize,
    pub caller_name: String,
    /// What pays for the memory this takes.
    records: Records,

    /// The originals of the caller's handle to it (`HANDLE_BADGE`) and of
    /// the capability to add to it (`COMPOSED_BADGE`; 0 for `start`).
    pub handle: usize,
    pub compositions: usize,

    /// The capabilities passed in the call, kept to give each process a
    /// copy.
    pub passed: Vec<usize>,

    /// The caller's capabilities to the exports of its component, for `start`.
    pub callers_caps: Vec<usize>,

    /// Every member added, by its full name, and those not started yet,
    /// kept until `enact`.
    pub members: Vec<String>,
    pub pending: Vec<Kept>,

    /// Whether it is ending in good order (`crate::finish`).
    pub is_finishing: bool,
    /// How the first member ended whose end ends the composition.
    pub main_end: Option<End>,
    /// How it ended, until somebody who waited for that has heard.
    pub ended: Option<End>,
    /// The call that waits for it to end.
    pub waiter: Option<Postponed>,
}

impl Composed {
    /// The full name of its member `name`.
    pub fn member(&self, name: &str) -> String {
        format!("{}/{name}", self.caller_name)
    }

    /// Forget it: its handle stops working.
    pub fn forget(self) {
        drop_original(self.handle);
        self.records.end();
    }

    /// Give back everything it holds but its handle: what the caller passed and
    /// was given, and the capability to add to it.
    fn release(&self) {
        for &cap in self.callers_caps.iter().chain(&self.passed) {
            drop_slot(cap);
        }

        if self.compositions != 0 {
            drop_original(self.compositions);
        }
    }
}

impl Supervisor {
    /// Runtime composition `c`, which must exist.
    pub fn composed(&self, c: usize) -> &Composed {
        self.composed[c]
            .as_ref()
            .expect("supervisor: no such composition")
    }

    /// Runtime composition `c`, which must exist, to change.
    pub fn composed_mut(&mut self, c: usize) -> &mut Composed {
        self.composed[c]
            .as_mut()
            .expect("supervisor: no such composition")
    }

    /// Make an empty composition for instance `caller` and return its index.
    /// The capabilities in the slots `passed` came with the caller's call, for its
    /// members, and are taken from there. With `compositions`, make a capability to
    /// add to it, too.
    pub fn new_composed(
        &mut self,
        caller: usize,
        passed: &[usize],
        compositions: bool,
    ) -> Result<usize, StartError> {
        let records = Records::new(self.instance(caller).memory.control)?;
        let c = free_place(&mut self.composed);
        let handle = match new_badged(self.endpoint, CLIENT_RIGHTS, HANDLE_BADGE + c as u64) {
            Ok(handle) => handle,
            Err(error) => {
                records.end();
                return Err(error);
            }
        };

        self.composed[c] = Some(Composed {
            caller,
            caller_name: self.instance(caller).name.clone(),
            records,
            handle,
            compositions: 0,
            passed: Vec::new(),
            callers_caps: Vec::new(),
            members: Vec::new(),
            pending: Vec::new(),
            is_finishing: false,
            main_end: None,
            ended: None,
            waiter: None,
        });

        let filled = self.fill_composed(c, passed, compositions);
        if filled.is_err() {
            self.end_composed(c, End::Stopped, false);
        }
        filled.map(|()| c)
    }

    /// The part of `new_composed` that may fail once composition `c` exists.
    fn fill_composed(
        &mut self,
        c: usize,
        passed: &[usize],
        compositions: bool,
    ) -> Result<(), StartError> {
        for &arrived in passed {
            let at = new_slot()?;
            self.composed_mut(c).passed.push(at);
            // One revoked meanwhile is gone.
            slot(at)
                .move_from(slot(arrived))
                .map_err(|_| StartError::BadComponent)?;
        }

        if compositions {
            let cap = new_badged(self.endpoint, CLIENT_RIGHTS, COMPOSED_BADGE + c as u64)?;
            self.composed_mut(c).compositions = cap;
        }
        Ok(())
    }

    /// End composition `c`, as `end`: stop its members that still run, give
    /// back what it holds, and answer its waiter once its memory is back. If nobody
    /// waits, keep how it ended for a later `wait`, or, not `keep` (its caller is gone),
    /// forget it. Once answered or forgotten, its handle stops working.
    pub fn end_composed(&mut self, c: usize, end: End, keep: bool) {
        let Some(mut composed) = self.composed[c].take() else {
            return;
        };
        if composed.ended.is_some() {
            // It ended before: only its handle is left.
            if keep || composed.waiter.is_some() {
                self.composed[c] = Some(composed);
            } else {
                composed.forget();
            }
            return;
        }

        self.stop_members(c);
        self.forget_exports(&composed.members);
        composed.release();

        if keep || composed.waiter.is_some() {
            composed.ended = Some(end);
            composed.pending.clear();
            composed.members.clear();
            self.composed[c] = Some(composed);
            self.answer_waiters();
        } else {
            composed.forget();
        }
    }

    /// How composition `c`, which exists, ended, if it has and its memory is back.
    pub fn ended(&self, c: usize) -> Option<End> {
        let end = self.composed(c).ended;
        end.filter(|_| !self.is_ending(c))
    }

    /// Answer those who wait for a composition that has ended, and forget it.
    pub fn answer_waiters(&mut self) {
        for c in 0..self.composed.len() {
            let is_waited_for = self.composed[c]
                .as_ref()
                .is_some_and(|composed| composed.waiter.is_some());
            if !is_waited_for {
                continue;
            }
            let Some(end) = self.ended(c) else {
                continue;
            };

            let composed = self.composed[c].take_if(|composed| composed.waiter.is_some());
            let mut composed = composed.expect("supervisor: a composition with a waiter");
            let waiter = composed.waiter.take();
            let waiter = waiter.expect("supervisor: a composition's waiter");
            // First, so that the waiter finds all of its memory back.
            composed.forget();

            let mut words = [0; RETURN_WORDS + 8];
            let reply = waiter.results::<wait_results::Owned>(&mut words, |results| {
                end.write(results.init_end());
                Ok(())
            });
            self.spare_replies.push(reply);
        }
    }

    /// Destroy the instances that are members of composition `c`, and what
    /// they started.
    fn stop_members(&mut self, c: usize) {
        for index in 0..self.instances.len() {
            let is_member = self.instances[index]
                .as_ref()
                .is_some_and(|instance| instance.composed == Some(c));
            if is_member {
                self.stop_started_by(index);
                let instance = self.instances[index].take().expect("supervisor: a member");
                self.close_channels_of(&instance.name, false);
                self.destroy(instance);
            }
        }
    }
}
