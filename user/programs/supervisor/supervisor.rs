//! The supervisor's state: what it holds, what runs and who serves whom; and
//! enacting its own composition. `crate::serve` has the messages that arrive.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::rpc;
use sap_interfaces::supervisor_capnp::{component, composition};
use sap_loader::Parent;
use sap_process::parent;
use sap_rpc::{Exception, Kind};
use sap_rt::abi::message::MAX_EXTRA_CAPS;
use sap_rt::abi::{object, rights};
use sap_rt::slots;
use sap_rt::timer::Alarm;

use crate::channels::Channel;
use crate::composed::Composed;
use crate::exports::{Client, Server};
use crate::instance::Instance;
use crate::message::{Kept, text};
use crate::objects::{new_object, slot};
use crate::overhead::Overhead;
use crate::programs::Programs;
use crate::serve::Reply;

/// The part of the badge on a capability to the supervisor that is an index; what
/// is above it says what the capability is for.
pub const BADGE_INDEX: usize = (1 << 56) - 1;
/// Badges on an instance's capabilities, each plus the instance's index: its
/// parent capability, also its fault handler, and its capability to the
/// Supervisor interface.
pub const INSTANCE_BADGE: usize = 1 << 56;
pub const API_BADGE: usize = 2 << 56;
/// Badges on a runtime composition's capabilities, each plus its index:
/// its caller's handle, and the capability to add to it.
pub const HANDLE_BADGE: usize = 3 << 56;
pub const COMPOSED_BADGE: usize = 4 << 56;
/// The badge on the capability to the supervisor's own `Compositions`.
pub const COMPOSITIONS_BADGE: usize = 5 << 56;

/// The rights of a client's capability to an export: call, and pass
/// capabilities both ways.
pub const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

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
    /// The supervisor has no free slots, nor memory for more.
    Full,
    /// Too little memory, or the loader failed.
    LoadFailed,
}

impl From<StartError> for Exception {
    fn from(error: StartError) -> Exception {
        match error {
            StartError::BadComponent => Exception::failed("malformed, or more than it may have"),
            StartError::NoSuchProgram => Exception::failed("no such program"),
            StartError::OverLimit => {
                Exception::new(Kind::Overloaded, "more memory than the account has")
            }
            StartError::Full => {
                Exception::new(Kind::Overloaded, "the supervisor is out of memory or slots")
            }
            StartError::LoadFailed => Exception::failed("the program couldn't be loaded"),
        }
    }
}

/// The kernel objects it hears of everything by, by their slots.
pub struct Objects {
    /// Where messages arrive.
    pub endpoint: usize,
    /// Bound to the thread that receives them.
    pub notification: usize,
    /// Signals that `Supervisor::start_paused` is to be called.
    pub timer: usize,
}

/// The supervisor's state. Capabilities are named by their slots in its
/// CNode.
pub struct Supervisor {
    /// The endpoint it receives on, which all the badged capabilities name, and the
    /// notification bound to its thread.
    pub endpoint: usize,
    pub notification: usize,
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

    /// The components with exports, and none in the places of those gone.
    pub servers: Vec<Option<Server>>,
    pub clients: Vec<Client>,
    /// The number that the next client's badge has: no two have the same.
    pub next_client: usize,
    /// The overhead accounts of the components added, and of those gone that
    /// left a channel; and the next one's number.
    pub overheads: Vec<Overhead>,
    pub next_overhead: usize,
    /// The channels between clients and servers, and the next one's number.
    pub channels: Vec<Channel>,
    pub next_channel: usize,

    /// What runs, by index, and none where nothing does.
    pub instances: Vec<Option<Instance>>,
    /// Components added through its own `Compositions`, kept until
    /// `enact`.
    pub pending: Vec<Kept>,
    /// Compositions started at runtime, by index, and none in the places of those
    /// forgotten.
    pub composed: Vec<Option<Composed>>,

    /// Reply objects not in use, for when one is kept by a waiter.
    pub spare_replies: Vec<usize>,

    /// What tells it that an instance is to be started again
    /// (`Supervisor::start_paused`).
    pub alarm: Alarm,
}

impl Supervisor {
    /// A supervisor that holds and runs nothing yet, and is reached through `objects`;
    /// `parent` is what the loader needs, and `programs` what it can start.
    pub fn new(objects: Objects, parent: Parent, programs: Programs) -> Self {
        let window =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for the receive window");
        let outgoing =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for what it gives");
        Self {
            endpoint: objects.endpoint,
            notification: objects.notification,
            window,
            outgoing,
            parent,
            programs,
            held: Vec::new(),
            grants: Vec::new(),
            servers: Vec::new(),
            clients: Vec::new(),
            next_client: 0,
            overheads: Vec::new(),
            next_overhead: 1,
            channels: Vec::new(),
            next_channel: 1,
            instances: Vec::new(),
            pending: Vec::new(),
            composed: Vec::new(),
            spare_replies: Vec::new(),
            alarm: Alarm::new(objects.timer),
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

    /// Run `composition` as the supervisor's own: make the endpoints for
    /// all its exports, so components can be clients of ones started later, then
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

    /// Answer `parent::INTERFACE`, which came with `caps` capabilities: the
    /// interface the first of them is for, if it is one the supervisor serves.
    pub fn own_interface(&self, caps: usize) -> Reply {
        let badge = match slot(self.window).badge_on(self.endpoint) {
            Ok(Some(badge)) if caps == 1 => badge,
            _ => 0,
        };
        let interface = match badge & !BADGE_INDEX {
            API_BADGE => rpc::supervisor::INTERFACE,
            HANDLE_BADGE => rpc::instance::INTERFACE,
            COMPOSED_BADGE | COMPOSITIONS_BADGE => rpc::compositions::INTERFACE,
            _ => return Reply::label(parent::NOT_MINE),
        };
        Reply {
            words: Vec::from([interface as usize]),
            ..Reply::label(0)
        }
    }

    /// A reply object for the next receive, after the last one was kept.
    pub fn fresh_reply(&mut self) -> usize {
        self.spare_replies.pop().unwrap_or_else(|| {
            new_object(self.parent.untyped, object::REPLY, 0).expect("supervisor: reply object")
        })
    }
}
