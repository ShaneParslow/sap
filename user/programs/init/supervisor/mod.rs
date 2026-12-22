//! The supervisor: starts the components of a composition
//! (`interfaces/system/supervisor.capnp`), gives each the capabilities its
//! description routes to it, enforces its limits, and restarts or ends it
//! when it fails. init creates the one supervisor there is, tells it what it
//! holds, has it `enact` the base composition, and passes it every message
//! that arrives (`handle`).
//!
//! Terms, and where each is:
//!
//! - A *component* is a description: a program, its limits, and where its
//!   imports come from (`message` reads and keeps them). An *instance* is
//!   one running (`instance`: starting, restarting, ending), its process
//!   built by `launch` from its `memory`.
//! - A component's *exports* are the endpoints it serves, which the
//!   supervisor owns, and their *clients* the components given capabilities
//!   to them (`exports`).
//! - The supervisor's own composition is the boot's. Components join it at
//!   runtime through the `Compositions` interface (`compose`), which the
//!   resolver uses.
//! - A *runtime composition* is one a component starts, and pays for
//!   (`composed`), through the Supervisor interface (`api`).
//!
//! Every capability the supervisor gives out to itself names init's one
//! endpoint, told apart by badge (the `_BADGE` constants). The supervisor
//! keeps the original of each and hands out copies, so revoking the original
//! cuts off every holder before the index in its badge is used again.
//! TODO: lazy start (design/processes.md in sap-docs).

mod api;
mod compose;
mod composed;
mod exports;
mod instance;
mod launch;
mod memory;
mod message;
mod objects;

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::memory_capnp::{ROOT_ACCOUNT, ROOT_CONTROL};
use sap_interfaces::supervisor_capnp::{Status, composition, export_ref};
use sap_loader::Parent;
use sap_process::parent;
use sap_rt::abi::message::MAX_EXTRA_CAPS;
use sap_rt::abi::{object, rights};
use sap_rt::endpoint::Give;
use sap_rt::slots;

use compose::Scope;
use composed::Composed;
use exports::{Client, Export};
use instance::Instance;
use message::{Kept, text};
use objects::{new_badged, new_object, slot};

/// Badges on an instance's capabilities, each plus the instance's index: its
/// parent capability, also its fault handler, and its capability to the
/// Supervisor interface.
const INSTANCE_BADGE: usize = 0x300;
const API_BADGE: usize = 0x400;
/// Badges on a runtime composition's capabilities, each plus its index:
/// its caller's handle, and the capability to add to it.
const HANDLE_BADGE: usize = 0x500;
const COMPOSED_BADGE: usize = 0x700;
/// The badge on the capability to the supervisor's own `Compositions`.
const COMPOSITIONS_BADGE: usize = 0x600;
/// The part of those badges that is an index.
const BADGE_INDEX: usize = 0xff;

/// How many instances the supervisor runs at once, and how many runtime
/// compositions it keeps.
const MAX_INSTANCES: usize = 16;
const MAX_COMPOSED: usize = 16;
const _: () = assert!(MAX_INSTANCES <= BADGE_INDEX + 1 && MAX_COMPOSED <= BADGE_INDEX + 1);

/// Slots in init's CNode for each instance's objects, while the loader
/// builds it.
const OBJECT_SLOTS: usize = 256;

/// The groups a supervisor may hold: names standing for a set of
/// capabilities whose number depends on the machine. `ram`: the RAM, as
/// untyped memory, for the memory manager.
const GROUPS: &[&str] = &["ram"];

/// The rights of a client's capability to an export: call, and pass
/// capabilities both ways.
const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

/// What init should do after `Supervisor::handle` handled a message.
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
    fn status(status: Status) -> Answer {
        Answer::Reply(status as usize, Vec::new(), Vec::new())
    }
}

/// Why a component couldn't be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The composition is malformed, or names a capability the supervisor
    /// doesn't hold or an export nobody declares.
    BadComponent,
    /// The boot pack has no program with its hash.
    NoSuchProgram,
    /// Its limits exceed the supervisor's own, or its account's.
    OverLimit,
    /// The supervisor runs `MAX_INSTANCES` already.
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

/// The supervisor's state. Capabilities are named by their slots in init's
/// CNode.
pub struct Supervisor {
    /// init's endpoint, which all the badged capabilities name.
    endpoint: usize,
    /// Where received capabilities arrive: `MAX_EXTRA_CAPS` slots.
    pub window: usize,
    /// What the loader needs of init to build processes; its untyped memory
    /// is also what the supervisor's own objects are made from.
    parent: Parent,
    /// The untyped memory instances' `untyped` limits are carved from.
    pool: usize,
    /// The capability to the supervisor's memory account and its control's,
    /// once a composition names the memory manager.
    account: Option<(usize, usize)>,

    /// The capabilities it holds, by name, for compositions to route from.
    held: Vec<(String, usize)>,
    /// The groups it holds, each a name of `GROUPS`.
    groups: Vec<(&'static str, Vec<usize>)>,
    /// Routes to what it holds that components added through
    /// `Compositions` may have: (component, held name).
    grants: Vec<(String, String)>,

    exports: Vec<Export>,
    clients: Vec<Client>,
    /// The badge the next client gets: from `ROUTE_BADGES` up, so neither
    /// unbadged calls nor capabilities a server mints are anybody's route.
    next_badge: usize,

    /// `MAX_INSTANCES` entries, on the heap: init's stack is small.
    instances: Vec<Option<Instance>>,
    /// Components added through its own `Compositions`, kept until
    /// `enact`.
    pending: Vec<Kept>,
    /// Compositions started at runtime, `MAX_COMPOSED` entries.
    composed: Vec<Option<Composed>>,

    /// Reply objects not in use, for when one is kept by a waiter.
    spare_replies: Vec<usize>,
}

impl Supervisor {
    /// A supervisor that holds and runs nothing yet. Its instances reach it
    /// on `endpoint`, which init receives on; `pool` is untyped memory to
    /// carve instances' from, and `parent` what the loader needs.
    pub fn new(endpoint: usize, pool: usize, parent: Parent) -> Self {
        let window =
            slots::alloc_range(MAX_EXTRA_CAPS).expect("init: slots for the receive window");
        Self {
            endpoint,
            window,
            parent,
            pool,
            account: None,
            held: Vec::new(),
            groups: Vec::new(),
            grants: Vec::new(),
            exports: Vec::new(),
            clients: Vec::new(),
            next_badge: parent::ROUTE_BADGES,
            instances: (0..MAX_INSTANCES).map(|_| None).collect(),
            pending: Vec::new(),
            composed: (0..MAX_COMPOSED).map(|_| None).collect(),
            spare_replies: Vec::new(),
        }
    }

    /// Hold `cap` under `name`, for compositions to route from.
    pub fn hold(&mut self, name: impl Into<String>, cap: usize) {
        self.held.push((name.into(), cap));
    }

    /// The capability held under `name`.
    fn held(&self, name: &str) -> Option<usize> {
        self.held
            .iter()
            .find(|(n, _)| n == name)
            .map(|&(_, cap)| cap)
    }

    /// Hold `caps` as group `name`, for routes to give together.
    pub fn hold_group(&mut self, name: &'static str, caps: Vec<usize>) {
        assert!(GROUPS.contains(&name), "init: no group {name}");
        self.groups.push((name, caps));
    }

    /// The capabilities held as group `name`.
    fn group(&self, name: &str) -> Option<&[usize]> {
        self.groups
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, caps)| &caps[..])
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
            self.make_exports(component)?;
        }

        if composition.has_accounts() {
            self.account = Some(self.root_account(composition.get_accounts()?)?);
        }

        for component in components {
            self.start(component)?;
        }
        Ok(())
    }

    /// Capabilities to the root memory account, which is all of the memory
    /// manager's memory, and to its control: `accounts` names the manager's
    /// export, and the manager knows them by these badges.
    fn root_account(&self, accounts: export_ref::Reader) -> Result<(usize, usize), StartError> {
        let component = text(accounts.get_component())?;
        let export = self
            .export(component, text(accounts.get_name())?)
            .ok_or(StartError::BadComponent)?;
        let endpoint = self.exports[export].endpoint;
        let account = new_badged(endpoint, CLIENT_RIGHTS, ROOT_ACCOUNT as usize);
        let control = new_badged(endpoint, rights::WRITE, ROOT_CONTROL as usize);
        Ok((account, control))
    }

    /// Handle a message that arrived on init's endpoint with `badge`:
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
            INSTANCE_BADGE if self.is_running(index) => self.serve_parent(index, label, words),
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

    /// A reply object for the next receive, after the last one was kept.
    pub fn fresh_reply(&mut self) -> usize {
        self.spare_replies.pop().unwrap_or_else(|| {
            new_object(self.parent.untyped, object::REPLY, 0).expect("init: reply object")
        })
    }

    /// Empty the receive window of anything a request left there.
    pub fn clear_window(&self) {
        for index in 0..MAX_EXTRA_CAPS {
            let _ = slot(self.window + index).delete();
        }
    }
}
