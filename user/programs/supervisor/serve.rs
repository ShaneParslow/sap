//! What the supervisor does with each message on its endpoint, by its badge:
//!
//! - what an instance says to its parent, or the kernel about its faults, is a plain
//!   message (`sap_process::parent`), handled by `crate::instance`;
//! - a call on one of the interfaces the supervisor serves (`supervisor.capnp`,
//!   `loader.capnp` and `power.capnp` in `interfaces/system/`) is a Cap'n Proto RPC
//!   message, through the kernel or on a channel (`sap_rpc::Listener`).
//!
//! The supervisor makes the channels between components (`crate::channels`), and takes
//! its own ends of those that are to itself from there, rather than from a parent, as
//! other servers do.

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use sap_interfaces::rpc;
use sap_rpc::{Answer, Answered, Exception, Message, Request, Serve};
use sap_rt::endpoint::{self, Give};
use sap_rt::println;
use sap_rt::slots::slot;

use crate::api::{Handle, StartsFor};
use crate::channels::OwnEnds;
use crate::compose::{Adds, Scope};
use crate::loads::{Loading, Loads};
use crate::power::{How, Power};
use crate::supervisor::{
    API_BADGE, BADGE_INDEX, COMPOSED_BADGE, COMPOSITIONS_BADGE, HANDLE_BADGE, INSTANCE_BADGE,
    LOADING_BADGE, POWER_BADGE, RUNNING_BADGE, Supervisor,
};

/// The supervisor, as `Listener::run_with` serves it. Only one of this and its
/// `OwnEnds` uses it at a time.
pub struct Service(Rc<RefCell<Supervisor>>);

impl Service {
    pub fn new(supervisor: Supervisor) -> Self {
        Service(Rc::new(RefCell::new(supervisor)))
    }

    /// Where the supervisor's own ends of channels come from.
    pub fn own_ends(&self) -> OwnEnds {
        OwnEnds(self.0.clone())
    }
}

impl Serve for Service {
    /// Answer a call on an object of the supervisor's, if it is still there.
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let supervisor = &mut *self.0.borrow_mut();
        let index = (request.badge & BADGE_INDEX) as usize;
        let composed = supervisor.composed.get(index).and_then(Option::as_ref);
        match request.badge & !BADGE_INDEX {
            API_BADGE if supervisor.is_running(index) => {
                let mut server = StartsFor {
                    supervisor,
                    caller: index,
                };
                rpc::supervisor::serve(&mut server, request, answer)
            }

            HANDLE_BADGE if composed.is_some() => {
                let handle = Handle {
                    supervisor,
                    composed: index,
                };
                handle.serve(request, answer)
            }

            COMPOSED_BADGE if composed.is_some_and(|c| c.ended.is_none() && !c.is_finishing) => {
                let scope = Scope::Composed(index);
                rpc::compositions::serve(&mut Adds { supervisor, scope }, request, answer)
            }
            COMPOSITIONS_BADGE if index == 0 && !supervisor.is_finishing => {
                let scope = Scope::Root;
                rpc::compositions::serve(&mut Adds { supervisor, scope }, request, answer)
            }

            LOADING_BADGE => rpc::loading::serve(&mut Loads(supervisor), request, answer),
            RUNNING_BADGE => {
                let number = request.badge & BADGE_INDEX;
                let mut loading = Loading { supervisor, number };
                rpc::running::serve(&mut loading, request, answer)
            }

            POWER_BADGE if let Some(how) = How::from_index(index) => {
                rpc::power::serve(&mut Power { supervisor, how }, request, answer)
            }

            _ => answer.exception(&Exception::failed("not an object of the supervisor's")),
        }
    }

    /// Something may be to be started again.
    fn signalled(&mut self) {
        self.0.borrow_mut().start_paused();
    }

    /// Handle what an instance says to its parent, or its fault. Whatever it is, it is
    /// answered: the sender may be there for a while yet, and as long as it waits for an
    /// answer, the supervisor can't use the reply object to receive anything else.
    fn message(&mut self, message: &Message<'_>, reply: usize) -> bool {
        if message.badge & !BADGE_INDEX != INSTANCE_BADGE {
            return false;
        }

        let supervisor = &mut *self.0.borrow_mut();
        let index = (message.badge & BADGE_INDEX) as usize;
        if !supervisor.is_running(index) {
            println!(
                "supervisor: ignored a message with label {} from an instance that is gone",
                message.label
            );
            Reply::label(REFUSED).send(reply);
            return true;
        }
        let answer =
            supervisor.serve_parent(index, message.label, message.words, message.capabilities);
        let answer = answer.unwrap_or_else(|| Reply::label(REFUSED));
        answer.send(reply);
        true
    }

    fn next_reply(&mut self) -> usize {
        self.0.borrow_mut().fresh_reply()
    }
}

/// The label of a refusal: any but 0, which programs take for one whatever they asked, and
/// the kernel for the answer to a fault that stops the thread.
const REFUSED: usize = 1;

/// A plain message that answers an instance.
pub struct Reply {
    pub label: usize,
    pub words: Vec<u64>,
    pub gives: Vec<Give>,
}

impl Reply {
    /// One with only a label.
    pub fn label(label: usize) -> Self {
        Reply {
            label,
            words: Vec::new(),
            gives: Vec::new(),
        }
    }

    /// Reply with it on the reply object in slot `reply`.
    fn send(&self, reply: usize) {
        let _ = endpoint::reply(reply, self.label, &self.words, &self.gives);
        // Those the caller had no room for go.
        for give in self.gives.iter().filter(|give| give.moved) {
            let _ = slot(give.cptr).delete();
        }
    }
}
