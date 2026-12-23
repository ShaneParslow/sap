//! The supervisor's state: what it holds, what runs and who serves whom;
//! enacting its own composition; and `Supervisor::handle`, which passes each
//! message that arrives to the module serving the interface it is for, by
//! its badge.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc;
use sap_interfaces::supervisor_capnp::{Status, component, composition};
use sap_loader::Parent;
use sap_process::parent;
use sap_rt::abi::message::MAX_EXTRA_CAPS;
use sap_rt::abi::{object, rights};
use sap_rt::endpoint::Give;
use sap_rt::slots;
use sap_rt::timer::Alarm;

use crate::channels::Channel;
use crate::compose::Scope;
use crate::composed::Composed;
use crate::exports::{Client, Export};
use crate::instance::Instance;
use crate::message::{Kept, text};
use crate::objects::{new_object, slot};
use crate::overhead::Overhead;
use crate::programs::Programs;

/// Badges on an instance's capabilities, each plus the instance's index: its
/// parent capability, also its fault handler, and its capability to the
/// Supervisor interface.
pub const INSTANCE_BADGE: usize = 0x300;
pub const API_BADGE: usize = 0x400;
/// Badges on a runtime composition's capabilities, each plus its index:
/// its caller's handle, and the capability to add to it.
pub const HANDLE_BADGE: usize = 0x500;
pub const COMPOSED_BADGE: usize = 0x700;
/// The badge on the capability to the supervisor's own `Compositions`.
pub const COMPOSITIONS_BADGE: usize = 0x600;
/// The part of those badges that is an index.
pub const BADGE_INDEX: usize = 0xff;

/// How many instances the supervisor runs at once, and how many runtime
/// compositions it keeps.
pub const MAX_INSTANCES: usize = 16;
pub const MAX_COMPOSED: usize = 16;
/// How many members the runtime compositions have in all, started or not.
pub const MAX_MEMBERS: usize = 32;
const _: () = assert!(MAX_INSTANCES <= BADGE_INDEX + 1 && MAX_COMPOSED <= BADGE_INDEX + 1);

/// The rights of a client's capability to an export: call, and pass
/// capabilities both ways.
pub const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

/// How to answer a message, after `Supervisor::handle` handled it.
pub enum Answer {
    /// Reply with this label, words and capabilities.
    Reply(usize, Vec<usize>, Vec<Give>),
    /// The caller is answered later; the reply object was kept, so receive
    /// with a new one (`Supervisor::fresh_reply`).
    Later,
    /// Nobody to answer (a send, or a faulted thread being destroyed).
    Nothing,
}

impl Answer {
    /// Reply with `status` alone.
    pub fn status(status: Status) -> Answer {
        Answer::Reply(status as usize, Vec::new(), Vec::new())
    }
}

/// Why a component couldn't be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The composition is malformed, or names a capability the supervisor
    /// doesn't hold or an export nobody declares.
    BadComponent,
    /// The supervisor has no program with its hash.
    NoSuchProgram,
    /// Its limits exceed the supervisor's own, or its account's.
    OverLimit,
    /// The supervisor has as much as it can keep: `MAX_INSTANCES`,
    /// `MAX_COMPOSED`, `MAX_MEMBERS`, or too few free slots.
    Full,
    /// Too little memory, or the loader failed.
    LoadFailed,
}

impl From<StartError> for Status {
    fn from(error: StartError) -> Status {
        match error {
            StartError::BadComponent => Status::BadRequest,
            StartError::NoSuchProgram => Status::NoSuchProgram,
            StartError::OverLimit => Status::OverLimit,
            StartError::Full => Status::Full,
            StartError::LoadFailed => Status::LoadFailed,
        }
    }
}

/// The supervisor's state. Capabilities are named by their slots in its
/// CNode.
pub struct Supervisor {
    /// The endpoint it receives on, which all the badged capabilities name.
    pub endpoint: usize,
    /// Where received capabilities arrive: `MAX_EXTRA_CAPS` slots.
    pub window: usize,
    /// Where capabilities made for a reply wait for it: as many. The reply
    /// moves them out.
    pub outgoing: usize,
    /// What the loader needs of the supervisor to build processes; its
    /// untyped memory is what the supervisor's own objects are made from.
    pub parent: Parent,
    /// The programs it can start.
    pub programs: Programs,

    /// The capabilities it holds, by name, for compositions to route from.
    pub held: Vec<(String, usize)>,
    /// Routes to what it holds that components added through
    /// `Compositions` may have: (component, held name).
    pub grants: Vec<(String, String)>,

    pub exports: Vec<Export>,
    pub clients: Vec<Client>,
    /// The badge the next client gets: from `ROUTE_BADGES` up, so neither
    /// unbadged calls nor capabilities a server mints are anybody's route.
    pub next_badge: usize,
    /// The overhead accounts of the components added, and of those gone that
    /// left a channel; and the next one's number.
    pub overheads: Vec<Overhead>,
    pub next_overhead: usize,
    /// The channels between clients and servers, and the next one's number.
    pub channels: Vec<Channel>,
    pub next_channel: usize,

    /// `MAX_INSTANCES` entries, on the heap: the stack is small.
    pub instances: Vec<Option<Instance>>,
    /// Components added through its own `Compositions`, kept until
    /// `enact`.
    pub pending: Vec<Kept>,
    /// Compositions started at runtime, `MAX_COMPOSED` entries.
    pub composed: Vec<Option<Composed>>,

    /// Reply objects not in use, for when one is kept by a waiter.
    pub spare_replies: Vec<usize>,

    /// What tells it that an instance is to be started again
    /// (`Supervisor::start_paused`).
    pub alarm: Alarm,
}

impl Supervisor {
    /// A supervisor that holds and runs nothing yet. Its instances reach it
    /// on `endpoint`, whose messages go to `handle`; `parent` is what the
    /// loader needs, and `programs` what it can start. When the timer in slot
    /// `timer` signals, `start_paused` is to be called.
    pub fn new(endpoint: usize, timer: usize, parent: Parent, programs: Programs) -> Self {
        let window =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for the receive window");
        let outgoing =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for what it gives");
        Self {
            endpoint,
            window,
            outgoing,
            parent,
            programs,
            held: Vec::new(),
            grants: Vec::new(),
            exports: Vec::new(),
            clients: Vec::new(),
            next_badge: parent::ROUTE_BADGES,
            overheads: Vec::new(),
            next_overhead: 1,
            channels: Vec::new(),
            next_channel: 1,
            instances: (0..MAX_INSTANCES).map(|_| None).collect(),
            pending: Vec::new(),
            composed: (0..MAX_COMPOSED).map(|_| None).collect(),
            spare_replies: Vec::new(),
            alarm: Alarm::new(timer),
        }
    }

    /// Hold `cap` under `name`, for compositions to route from.
    pub fn hold(&mut self, name: impl Into<String>, cap: usize) {
        self.held.push((name.into(), cap));
    }

    /// The capability held under `name`.
    pub fn held(&self, name: &str) -> Option<usize> {
        self.held
            .iter()
            .find(|(n, _)| n == name)
            .map(|&(_, cap)| cap)
    }

    /// Let component `component`, added through the supervisor's own
    /// `Compositions`, have a route to what the supervisor holds as `held`
    /// (or the Supervisor interface, as "supervisor", or the end
    /// "endComposition").
    pub fn grant(&mut self, component: &str, held: &str) {
        self.grants.push((component.into(), held.into()));
    }

    /// Run `composition` as the supervisor's own: make the endpoints of all
    /// its exports, so components can be clients of ones started later, then
    /// start its components, in order.
    pub fn enact(&mut self, composition: composition::Reader) -> Result<(), StartError> {
        let components = composition.get_components()?;
        for component in components {
            self.add_own(component)?;
        }

        for component in components {
            self.start(component)?;
        }
        Ok(())
    }

    /// Take `component` into the supervisor's own composition, which pays for
    /// its overhead, and make its exports.
    pub fn add_own(&mut self, component: component::Reader) -> Result<(), StartError> {
        let name = text(component.get_name())?;
        if self.overhead(name).is_ok() {
            return Err(StartError::BadComponent);
        }
        self.new_overhead(name, component, None)?;
        self.make_exports(name, component)
    }

    /// Handle a message that arrived on the supervisor's endpoint with `badge`:
    /// `label`, `words`, and `caps` capabilities in the receive window, with
    /// the reply object `reply`. `None` if the badge isn't one of the
    /// supervisor's, or what it stood for is gone.
    pub fn handle(
        &mut self,
        badge: usize,
        label: usize,
        words: &[usize],
        caps: usize,
        reply: usize,
    ) -> Option<Answer> {
        let index = badge & BADGE_INDEX;
        let composed = self.composed.get(index).and_then(Option::as_ref);
        let answer = match badge & !BADGE_INDEX {
            INSTANCE_BADGE if self.is_running(index) => {
                self.serve_parent(index, label, words, caps)
            }
            API_BADGE if self.is_running(index) => self.serve_api(index, label, words, caps),
            HANDLE_BADGE if composed.is_some() => self.serve_handle(index, label, reply),

            COMPOSED_BADGE if composed.is_some_and(|c| c.ended.is_none()) => {
                self.serve_compositions(Scope::Composed(index), label, words)
            }
            COMPOSITIONS_BADGE if index == 0 => self.serve_compositions(Scope::Root, label, words),

            _ => return None,
        };
        Some(answer)
    }

    /// Answer `parent::INTERFACE`, which came with `caps` capabilities: the
    /// interface the first of them is for, if it is one the supervisor serves.
    pub fn own_interface(&self, caps: usize) -> Answer {
        let badge = match slot(self.window).badge_on(self.endpoint) {
            Ok(Some(badge)) if caps == 1 => badge,
            _ => 0,
        };
        let interface = match badge & !BADGE_INDEX {
            API_BADGE => rpc::supervisor::INTERFACE,
            HANDLE_BADGE => rpc::instance::INTERFACE,
            COMPOSED_BADGE | COMPOSITIONS_BADGE => rpc::compositions::INTERFACE,
            _ => return Answer::Reply(parent::NOT_MINE, Vec::new(), Vec::new()),
        };
        Answer::Reply(0, vec![interface as usize], Vec::new())
    }

    /// A reply object for the next receive, after the last one was kept.
    pub fn fresh_reply(&mut self) -> usize {
        self.spare_replies.pop().unwrap_or_else(|| {
            new_object(self.parent.untyped, object::REPLY, 0).expect("supervisor: reply object")
        })
    }

    /// Empty the receive window of anything a request left there.
    pub fn clear_window(&self) {
        for index in 0..MAX_EXTRA_CAPS {
            let _ = slot(self.window + index).delete();
        }
    }
}
