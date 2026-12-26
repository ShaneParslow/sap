//! The supervisor's state: what it holds, what runs and who serves whom; and
//! enacting its own composition. `crate::serve` has the messages that arrive.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::loader_capnp::{LOADERS_PARENT, LOADING};
use sap_interfaces::rpc;
use sap_interfaces::supervisor_capnp::{component, composition};
use sap_process::parent;
use sap_rpc::{Exception, Kind};
use sap_rt::abi::message::MAX_EXTRA_CAPS;
use sap_rt::abi::{object, rights};
use sap_rt::slots;
use sap_rt::timer::Alarm;

use crate::channels::Channel;
use crate::composed::Composed;
use crate::exports::{Client, Server};
use crate::instance::{End, Instance};
use crate::loads::{Ending, Load};
use crate::message::{Kept, text};
use crate::objects::{new_object, slot};
use crate::overhead::Overhead;
use crate::serve::Reply;

/// The part of the badge on a capability to the supervisor that is an index; what
/// is above it says what the capability is for.
pub const BADGE_INDEX: u64 = (1 << 56) - 1;
/// Badges on an instance's capabilities, each plus the instance's index: its
/// parent capability, also its fault handler, and its capability to the
/// Supervisor interface.
pub const INSTANCE_BADGE: u64 = 1 << 56;
pub const API_BADGE: u64 = 2 << 56;
/// Badges on a runtime composition's capabilities, each plus its index:
/// its caller's handle, and the capability to add to it.
pub const HANDLE_BADGE: u64 = 3 << 56;
pub const COMPOSED_BADGE: u64 = 4 << 56;
/// The badge on the capability to the supervisor's own `Compositions`.
pub const COMPOSITIONS_BADGE: u64 = 5 << 56;
/// Badges on the loader's capabilities: to `Loading`, which it has from the start, and
/// to the `Running` of each load, plus its number.
pub const LOADING_BADGE: u64 = 6 << 56;
pub const RUNNING_BADGE: u64 = 7 << 56;
/// The badges on the capabilities to turn the machine off or start it again, each plus
/// `crate::power::How`.
pub const POWER_BADGE: u64 = 8 << 56;

/// Whoever started the loader gave it the first, and one as instance 0 has.
const _: () = assert!(LOADING_BADGE == LOADING && INSTANCE_BADGE == LOADERS_PARENT);

/// The rights of a client's capability to an export: call, and pass
/// capabilities both ways.
pub const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

/// Why a component couldn't be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The composition is malformed, or names a capability the supervisor
    /// doesn't hold or an export nobody declares.
    BadComponent,
    /// Its limits exceed the supervisor's own, or its account's.
    OverLimit,
    /// The supervisor has no free slots, nor memory for more.
    Full,
}

impl From<StartError> for Exception {
    fn from(error: StartError) -> Exception {
        match error {
            StartError::BadComponent => Exception::failed("malformed, or more than it may have"),
            StartError::OverLimit => {
                Exception::new(Kind::Overloaded, "more memory than the account has")
            }
            StartError::Full => {
                Exception::new(Kind::Overloaded, "the supervisor is out of memory or slots")
            }
        }
    }
}

/// The kernel objects it hears of everything by, and what it needs to make more, by their
/// slots.
pub struct Objects {
    /// Where messages arrive.
    pub endpoint: usize,
    /// Bound to the thread that receives them.
    pub notification: usize,
    /// Signals that `Supervisor::start_paused` is to be called.
    pub timer: usize,
    /// Untyped memory for its own objects.
    pub memory: usize,
    /// The loader's notification.
    pub loader: usize,
    /// Ticks per second of the time counter, and how many CPUs there are.
    pub timer_hz: u64,
    pub cpus: usize,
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
    /// The untyped memory that its own objects are made from.
    pub memory: usize,
    pub timer_hz: u64,
    /// How many CPUs there are, and which one the next component runs on: they take turns
    /// (`crate::loads`).
    pub cpus: usize,
    pub next_cpu: usize,

    /// The capabilities it holds, by name, for compositions to route from.
    pub held: Vec<(String, usize)>,
    /// Routes to what it holds that components added through
    /// `Compositions` may have: (component, held name).
    pub grants: Vec<(String, String)>,

    /// The components with exports, and none in the places of those gone.
    pub servers: Vec<Option<Server>>,
    pub clients: Vec<Client>,
    /// The number that the next client's badge has: no two have the same.
    pub next_client: u64,
    /// The overhead accounts of the components added, and of those gone that
    /// left a channel; and the next one's number.
    pub overheads: Vec<Overhead>,
    pub next_overhead: usize,
    /// The channels between clients and servers, and the next one's number.
    pub channels: Vec<Channel>,
    pub next_channel: u64,

    /// What runs, by index, and none where nothing does.
    pub instances: Vec<Option<Instance>>,
    /// What the loader is to make run, or is at, in order; the next one's number; and
    /// the memory that is given back once it is done (`crate::loads`).
    pub loads: Vec<Load>,
    pub next_load: u64,
    pub ending: Vec<Ending>,
    /// What to signal when there is one more.
    pub loader: usize,
    /// Components added through its own `Compositions`, kept until
    /// `enact`.
    pub pending: Vec<Kept>,
    /// Whether its own composition is ending in good order (`crate::finish`), and how the
    /// first of its components ended whose end would have ended it.
    pub is_finishing: bool,
    /// Whether the machine is to start again when the supervisor exits, rather than be
    /// turned off.
    pub restarts: bool,
    pub main_end: Option<End>,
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
    /// A supervisor that holds and runs nothing yet, and is reached through `objects`.
    pub fn new(objects: Objects) -> Self {
        let window =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for the receive window");
        let outgoing =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("supervisor: slots for what it gives");
        Self {
            endpoint: objects.endpoint,
            notification: objects.notification,
            window,
            outgoing,
            memory: objects.memory,
            timer_hz: objects.timer_hz,
            cpus: objects.cpus,
            // This one's own is busy enough while others start.
            next_cpu: 1 % objects.cpus,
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
            loads: Vec::new(),
            next_load: 0,
            ending: Vec::new(),
            loader: objects.loader,
            pending: Vec::new(),
            is_finishing: false,
            restarts: false,
            main_end: None,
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
            LOADING_BADGE => rpc::loading::INTERFACE,
            RUNNING_BADGE => rpc::running::INTERFACE,
            POWER_BADGE => rpc::power::INTERFACE,
            _ => return Reply::label(parent::NOT_MINE),
        };
        Reply {
            words: Vec::from([interface]),
            ..Reply::label(0)
        }
    }

    /// A reply object for the next receive, after the last one was kept.
    pub fn fresh_reply(&mut self) -> usize {
        self.spare_replies.pop().unwrap_or_else(|| {
            new_object(self.memory, object::REPLY, 0).expect("supervisor: reply object")
        })
    }
}
