//! Runtime compositions: compositions a running component started, through
//! the Supervisor interface (`crate::api`), and pays for. This file has what
//! the supervisor keeps for one, and its beginning and end; its members are
//! added and started through `crate::compose`.
//!
//! A member is named after the caller ("check/helper"). Its memory is a
//! child of the caller's account, which also pays for the members' exports'
//! endpoints, so a caller can spend only its own memory. The supervisor
//! uses the account it made for the caller, not one passed to it: it can't
//! tell what a capability that isn't its own leads to, and a call on it
//! might never be answered. A composition ends with its caller.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::supervisor_capnp::Status;
use sap_interfaces::supervisor_capnp::instance::wait_results;
use sap_interfaces::words;
use sap_rt::abi::rights;
use sap_rt::{account, endpoint};

use crate::instance::End;
use crate::message::Kept;
use crate::objects::{drop_original, drop_slot, new_badged, new_slot, slot};
use crate::supervisor::{CLIENT_RIGHTS, COMPOSED_BADGE, HANDLE_BADGE, StartError, Supervisor};

/// A composition started at runtime for a caller. Capabilities are named by
/// their slots.
pub struct Composed {
    /// The index of the instance that made it, and its name, which its
    /// members' names start with.
    pub caller: usize,
    pub caller_name: String,

    /// The originals of the caller's handle to it (`HANDLE_BADGE`) and of
    /// the capability to add to it (`COMPOSED_BADGE`; 0 for `start`).
    pub handle: usize,
    pub compositions: usize,

    /// The capabilities passed in the call, kept to give each process a
    /// copy.
    pub passed: Vec<usize>,

    /// The chunk of its account the members' exports' endpoints are made from (its
    /// id and slot), once a member has exports; the endpoints; the caller's
    /// capabilities to them, for `start`.
    pub chunk: Option<(u64, usize)>,
    pub endpoints: Vec<usize>,
    pub callers_caps: Vec<usize>,

    /// Every member added, by its full name, and those not started yet,
    /// kept until `enact`.
    pub members: Vec<String>,
    pub pending: Vec<Kept>,

    /// How it ended, while nobody has waited for it yet.
    pub ended: Option<End>,
    /// The reply object of a caller waiting for it to end.
    pub waiter: Option<usize>,
}

impl Composed {
    /// The full name of its member `name`.
    pub fn member(&self, name: &str) -> String {
        format!("{}/{name}", self.caller_name)
    }

    /// Give back everything it holds but its handle: its members' endpoints,
    /// what the caller passed and was given, and the capability to add to
    /// it. `payer` is the caller's account.
    fn release(&self, payer: usize) {
        if let Some((id, chunk)) = self.chunk {
            let _ = account::release(payer, id);
            drop_slot(chunk);
        }

        let caps = self.endpoints.iter();
        for &cap in caps.chain(&self.callers_caps).chain(&self.passed) {
            drop_slot(cap);
        }

        if self.compositions != 0 {
            drop_original(self.compositions);
        }
    }
}

/// Answer a `wait` on the reply object `reply`: the composition ended as
/// `end`.
pub fn answer_wait(reply: usize, end: End) {
    let mut scratch = [0u64; 8];
    let mut allocator = SingleSegmentAllocator::new(sap_ring::as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<wait_results::Builder>().init_end();
    match end {
        End::Exited(code) => root.set_exited(code),
        End::Faulted(label) => root.set_faulted(label),
        End::Stopped => root.set_stopped(()),
    }

    let mut out = [0usize; 8];
    let length = words::pack(&message, &mut out).expect("supervisor: a wait reply fits");
    let _ = endpoint::reply(reply, Status::Ok as usize, &out[..length], &[]);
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
    /// The receive window holds the capabilities of the caller's call, `caps`
    /// of them, passed for its members, which are taken out of it. With
    /// `compositions`, make a capability to add to it, too.
    pub fn new_composed(
        &mut self,
        caller: usize,
        caps: usize,
        compositions: bool,
    ) -> Result<usize, StartError> {
        let free = self.composed.iter().position(Option::is_none);
        let c = free.ok_or(StartError::Full)?;

        let handle_rights = rights::WRITE | rights::GRANT_REPLY;
        let handle = new_badged(self.endpoint, handle_rights, HANDLE_BADGE + c)?;

        self.composed[c] = Some(Composed {
            caller,
            caller_name: self.instance(caller).name.clone(),
            handle,
            compositions: 0,
            passed: Vec::new(),
            chunk: None,
            endpoints: Vec::new(),
            callers_caps: Vec::new(),
            members: Vec::new(),
            pending: Vec::new(),
            ended: None,
            waiter: None,
        });

        let filled = self.fill_composed(c, caps, compositions);
        if filled.is_err() {
            self.end_composed(c, End::Stopped, false);
        }
        filled.map(|()| c)
    }

    /// The part of `new_composed` that may fail once composition `c` exists.
    fn fill_composed(
        &mut self,
        c: usize,
        caps: usize,
        compositions: bool,
    ) -> Result<(), StartError> {
        for index in 0..caps {
            let at = new_slot()?;
            self.composed_mut(c).passed.push(at);
            // One revoked meanwhile is gone.
            slot(at)
                .move_from(slot(self.window + index))
                .map_err(|_| StartError::BadComponent)?;
        }

        if compositions {
            let rights = CLIENT_RIGHTS & !rights::GRANT;
            let cap = new_badged(self.endpoint, rights, COMPOSED_BADGE + c)?;
            self.composed_mut(c).compositions = cap;
        }
        Ok(())
    }

    /// End composition `c`, as `end`: stop its members that still run, give
    /// back what it holds, and answer its waiter. If nobody waits, keep how
    /// it ended for a later `wait`, or, not `keep` (its caller is gone),
    /// forget it. Once answered or forgotten, its handle stops working.
    pub fn end_composed(&mut self, c: usize, end: End, keep: bool) {
        let Some(mut composed) = self.composed[c].take() else {
            return;
        };
        if composed.ended.is_some() {
            // It ended before: only its handle is left.
            if keep {
                self.composed[c] = Some(composed);
            } else {
                drop_original(composed.handle);
            }
            return;
        }

        self.stop_members(c);
        self.forget_exports(&composed.members);
        let caller = self.instance(composed.caller);
        composed.release(caller.memory.account);

        if let Some(waiter) = composed.waiter.take() {
            answer_wait(waiter, end);
            self.spare_replies.push(waiter);
            drop_original(composed.handle);
        } else if keep {
            composed.ended = Some(end);
            composed.pending.clear();
            composed.members.clear();
            self.composed[c] = Some(composed);
        } else {
            drop_original(composed.handle);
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
