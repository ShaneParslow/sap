//! Exports, what components serve, and their clients.
//!
//! The supervisor makes one endpoint for all exports of a component, from the
//! component's overhead (`crate::overhead`), before the component starts, so
//! clients can be given capabilities to it at once, and it outlives the
//! component's instances. One, since a thread can receive on only one. The
//! server gets the receive side. Each client gets a capability with a badge of
//! its own, which also says which export it is to (`parent::export_called`), and
//! the server asks which component a badge stands for (`parent::CLIENT`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::component_capnp::export;
use sap_interfaces::supervisor_capnp::component;
use sap_process::parent;
use sap_rt::abi::{object, rights};
use sap_rt::endpoint::Give;

use crate::message::text;
use crate::objects::{new_badged, slot};
use crate::serve::Reply;
use crate::supervisor::{CLIENT_RIGHTS, StartError, Supervisor};

/// What the supervisor keeps for a component that has exports. Capabilities are
/// named by their slots.
pub struct Server {
    /// The component's full name.
    pub component: String,
    pub endpoint: usize,
    /// The notification that the channels of its clients signal
    /// (`crate::channels`). It outlives the component's instances, as the endpoint
    /// does.
    pub notification: usize,
    /// Whether clients may open channels to it.
    pub takes_channels: bool,
    exports: Vec<Export>,
}

/// One of a component's exports.
struct Export {
    name: String,
    /// The interface's type id; 0 for unchecked.
    interface: u64,
    has_parts: bool,
}

/// Which export: of the server at place `server` of `Supervisor::servers`, the one
/// with this number among those it declares.
#[derive(Clone, Copy)]
pub struct ExportId {
    server: usize,
    number: usize,
}

/// A capability made for a client of an export.
pub struct Client {
    pub badge: u64,
    /// The place of the export's server in `Supervisor::servers`.
    server: usize,
    /// The component it was made for.
    pub component: String,
}

/// The exports a component's description declares.
type Declared<'a> = capnp::struct_list::Reader<'a, export::Owned>;

/// What to keep of the exports `declared`: no two may have the same name.
fn exports_of(declared: Declared) -> Result<Vec<Export>, StartError> {
    if declared.len() as usize > parent::MAX_EXPORTS {
        return Err(StartError::BadComponent);
    }
    let mut exports: Vec<Export> = Vec::new();
    for export in declared {
        let name = text(export.get_name())?;
        if exports.iter().any(|earlier| earlier.name == name) {
            return Err(StartError::BadComponent);
        }
        exports.push(Export {
            name: name.into(),
            interface: export.get_interface(),
            has_parts: export.get_has_parts(),
        });
    }
    Ok(exports)
}

impl Supervisor {
    /// What it keeps for `component`'s exports, if it has any.
    pub fn server(&self, component: &str) -> Option<&Server> {
        let mut servers = self.servers.iter().flatten();
        servers.find(|server| server.component == component)
    }

    /// Export `name` of `component`, if it has one.
    pub fn export(&self, component: &str, name: &str) -> Option<ExportId> {
        self.servers.iter().enumerate().find_map(|(place, server)| {
            let server = server.as_ref()?;
            let mut exports = server.exports.iter();
            let number = exports.position(|export| export.name == name)?;
            let export = ExportId {
                server: place,
                number,
            };
            (server.component == component).then_some(export)
        })
    }

    /// The server of an export that was just found.
    fn server_of(&self, export: ExportId) -> &Server {
        let server = self.servers[export.server].as_ref();
        server.expect("supervisor: an export's server")
    }

    /// The type id of the interface that `export` serves; 0 for unchecked.
    pub fn interface_of(&self, export: ExportId) -> u64 {
        self.server_of(export).exports[export.number].interface
    }

    /// Whether a route may name `part` of `export`.
    pub fn has_part(&self, export: ExportId, part: u16) -> bool {
        part == 0 || self.server_of(export).exports[export.number].has_parts
    }

    /// Make the endpoint for the exports of `component`, named `name` in full, if
    /// it has any, from the memory of its overhead.
    pub fn make_exports(
        &mut self,
        name: &str,
        component: component::Reader,
    ) -> Result<(), StartError> {
        let exports = exports_of(component.get_exports()?)?;
        if exports.is_empty() {
            return Ok(());
        }

        let overhead = self.overhead(name)?;
        let server = Server {
            component: name.into(),
            endpoint: overhead.make(object::ENDPOINT)?,
            notification: overhead.make(object::NOTIFICATION)?,
            takes_channels: component.get_takes_channels(),
            exports,
        };
        match self.servers.iter_mut().find(|place| place.is_none()) {
            Some(place) => *place = Some(server),
            None => self.servers.push(Some(server)),
        }
        Ok(())
    }

    /// A capability to call `export`, or `part` of it if that isn't 0, with a badge of its
    /// own, made for `component`, in a new slot. The caller adds the client to
    /// `Supervisor::clients` once the capability is given.
    pub fn client_cap(
        &mut self,
        export: ExportId,
        part: u16,
        component: &str,
    ) -> Result<(usize, Client), StartError> {
        let number = (export.number as u64) << parent::EXPORT_SHIFT;
        let part = u64::from(part) << parent::PART_SHIFT;
        let badge = parent::ROUTE_BADGES | number | part | self.next_client;
        self.next_client += 1;

        let cap = new_badged(self.server_of(export).endpoint, CLIENT_RIGHTS, badge)?;
        let client = Client {
            badge,
            server: export.server,
            component: component.into(),
        };
        Ok((cap, client))
    }

    /// `components` are gone for good: forget their exports and delete their
    /// endpoints, and with them every capability to them. The other servers keep
    /// their places in the table, which clients name them by; the places of those
    /// gone, which have no clients left, are used again.
    pub fn forget_exports(&mut self, components: &[String]) {
        for component in components {
            self.close_channels_of(component, false);
        }
        for place in &mut self.servers {
            place.take_if(|server| components.contains(&server.component));
        }
        let servers = &self.servers;
        self.clients
            .retain(|client| servers[client.server].is_some());
        for component in components {
            self.end_overhead(component);
        }
    }

    /// Answer instance `index`'s question which component `badge` stands
    /// for (`parent::CLIENT`): its name, if the badge is of a client of one
    /// of the instance's exports.
    pub fn name_client(&self, index: usize, badge: u64) -> Reply {
        let asker = &self.instance(index).name;
        let is_askers = |client: &Client| {
            let server = self.servers[client.server].as_ref();
            server.is_some_and(|server| server.component == *asker)
        };
        let mut clients = self.clients.iter();
        let client = clients.find(|client| client.badge == badge && is_askers(client));
        let Some(client) = client else {
            return Reply::label(parent::NO_SUCH_CLIENT);
        };

        let name = client.component.as_bytes();
        let name = &name[..name.len().min(parent::MAX_NAME)];
        let mut words = vec![0; 1 + name.len().div_ceil(8)];
        words[0] = name.len() as u64;
        for (i, &byte) in name.iter().enumerate() {
            words[1 + i / 8] |= u64::from(byte) << (8 * (i % 8));
        }
        Reply {
            words,
            ..Reply::label(0)
        }
    }

    /// Whether `component` has a capability to an export of `server`.
    pub fn is_client_of(&self, component: &str, server: &str) -> bool {
        self.clients.iter().any(|client| {
            let its_server = self.servers[client.server].as_ref();
            client.component == component && its_server.is_some_and(|s| s.component == server)
        })
    }

    /// The notification of instance `index`: the one its exports' channels signal, or, if
    /// it has no exports, one that is made the first time.
    pub fn notification_of(&mut self, index: usize) -> Result<usize, StartError> {
        let name = self.instance(index).name.clone();
        match self.server(&name) {
            Some(server) => Ok(server.notification),
            None => self.overhead(&name)?.notification(),
        }
    }

    /// Answer instance `index`'s `parent::NOTIFICATION`.
    pub fn give_notification(&mut self, index: usize) -> Reply {
        let refused = Reply::label(parent::NO_NOTIFICATION);
        let Ok(own) = self.notification_of(index) else {
            return refused;
        };

        let copy = slot(self.outgoing);
        let both = rights::READ | rights::WRITE;
        match copy.copy_from(slot(own), both) {
            Ok(()) => Reply {
                gives: vec![Give::moved(self.outgoing)],
                ..Reply::label(0)
            },
            Err(_) => refused,
        }
    }
}
