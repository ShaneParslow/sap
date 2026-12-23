//! Exports, the endpoints components serve, and their clients.
//!
//! The supervisor owns the exports: it makes each one's endpoint, from the
//! component's overhead (`crate::overhead`), before the component starts, so
//! clients can be given capabilities to it at once, and it outlives the
//! component's instances. The server gets the receive side. Each client gets a
//! capability with a badge of its own, and the server asks which component a
//! badge stands for (`parent::CLIENT`).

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
use crate::supervisor::{Answer, CLIENT_RIGHTS, StartError, Supervisor};

/// An endpoint a component serves.
pub struct Export {
    pub component: String,
    pub name: String,
    /// The endpoint's slot; 0 once it is gone.
    pub endpoint: usize,
    /// The slot of its component's notification, which the channels of its
    /// clients signal (`crate::channels`). It outlives the component's
    /// instances, as the endpoint does; one for all the component's exports,
    /// since a thread that waits for calls can wait for only one.
    pub notification: usize,
    /// The interface's type id; 0 for unchecked.
    pub interface: u64,
    /// Whether its server takes channels (`crate::channels`).
    pub takes_channels: bool,
}

/// A capability made for a client of an export.
pub struct Client {
    pub badge: usize,
    /// Its index in `Supervisor::exports`.
    pub export: usize,
    /// The component it was made for.
    pub component: String,
}

/// The exports a component's description declares.
type Declared<'a> = capnp::struct_list::Reader<'a, export::Owned>;

/// Check that no two of `exports` have the same name.
fn check_names_differ(exports: Declared) -> Result<(), StartError> {
    for (index, export) in exports.iter().enumerate() {
        let name = text(export.get_name())?;
        for earlier in exports.iter().take(index) {
            if text(earlier.get_name())? == name {
                return Err(StartError::BadComponent);
            }
        }
    }
    Ok(())
}

impl Supervisor {
    /// The index of export `name` of `component`, if it has a live one.
    pub fn export(&self, component: &str, name: &str) -> Option<usize> {
        self.exports
            .iter()
            .position(|e| e.endpoint != 0 && e.component == component && e.name == name)
    }

    /// Whether `component` has any export left.
    pub fn has_exports(&self, component: &str) -> bool {
        let mut exports = self.exports.iter();
        exports.any(|export| export.endpoint != 0 && export.component == component)
    }

    /// Record that `endpoint` is `component`'s export described by `export`,
    /// and `notification` what its clients' channels signal, in the place of
    /// one that is gone if there is any.
    fn add_export(
        &mut self,
        component: &str,
        export: export::Reader,
        endpoint: usize,
        notification: usize,
    ) -> Result<(), StartError> {
        let export = Export {
            component: component.into(),
            name: text(export.get_name())?.into(),
            endpoint,
            notification,
            interface: export.get_interface(),
            takes_channels: export.get_takes_channels(),
        };
        match self.exports.iter_mut().find(|e| e.endpoint == 0) {
            Some(gone) => *gone = export,
            None => self.exports.push(export),
        }
        Ok(())
    }

    /// Make the endpoints of the exports of `component`, named `name` in full,
    /// from the memory of its overhead.
    pub fn make_exports(
        &mut self,
        name: &str,
        component: component::Reader,
    ) -> Result<(), StartError> {
        let exports = component.get_exports()?;
        check_names_differ(exports)?;
        if exports.is_empty() {
            return Ok(());
        }

        let notification = self.overhead(name)?.make(object::NOTIFICATION)?;
        for export in exports {
            let endpoint = self.overhead(name)?.make(object::ENDPOINT)?;
            self.add_export(name, export, endpoint, notification)?;
        }
        Ok(())
    }

    /// A capability to call export `export` (by index) with a badge of its
    /// own, made for `component`, in a new slot. The caller adds the client
    /// to `Supervisor::clients` once the capability is given.
    pub fn client_cap(
        &mut self,
        export: usize,
        component: &str,
    ) -> Result<(usize, Client), StartError> {
        let badge = self.next_badge;
        self.next_badge += 1;

        let cap = new_badged(self.exports[export].endpoint, CLIENT_RIGHTS, badge)?;
        let client = Client {
            badge,
            export,
            component: component.into(),
        };
        Ok((cap, client))
    }

    /// `components` are gone for good: forget their exports, delete the
    /// endpoints, and with them every capability to them. The others keep their
    /// places in the table, since clients name exports by index; the places
    /// of those gone, which have no clients left, are used again.
    pub fn forget_exports(&mut self, components: &[String]) {
        for component in components {
            self.close_channels_of(component, false);
        }
        for export in &mut self.exports {
            if components.contains(&export.component) {
                export.endpoint = 0;
            }
        }
        let exports = &self.exports;
        self.clients
            .retain(|client| exports[client.export].endpoint != 0);
        for component in components {
            self.end_overhead(component);
        }
    }

    /// Answer instance `index`'s question which component `badge` stands
    /// for (`parent::CLIENT`): its name, if the badge is of a client of one
    /// of the instance's exports.
    pub fn name_client(&self, index: usize, badge: usize) -> Answer {
        let asker = &self.instance(index).name;
        let client = self
            .clients
            .iter()
            .find(|c| c.badge == badge && self.exports[c.export].component == *asker);
        let Some(client) = client else {
            return Answer::Reply(parent::NO_SUCH_CLIENT, Vec::new(), Vec::new());
        };

        let name = client.component.as_bytes();
        let name = &name[..name.len().min(parent::MAX_NAME)];
        let mut words = vec![0usize; 1 + name.len().div_ceil(8)];
        words[0] = name.len();
        for (i, &byte) in name.iter().enumerate() {
            words[1 + i / 8] |= (byte as usize) << (8 * (i % 8));
        }
        Answer::Reply(0, words, Vec::new())
    }

    /// Answer instance `index`'s `parent::NOTIFICATION`: the one its exports'
    /// channels signal, if it has any exports.
    pub fn give_notification(&mut self, index: usize) -> Answer {
        let refused = Answer::Reply(parent::NO_NOTIFICATION, Vec::new(), Vec::new());
        let asker = &self.instance(index).name;
        let mut exports = self.exports.iter();
        let own = exports.find(|export| export.endpoint != 0 && export.component == *asker);
        let Some(own) = own else {
            return refused;
        };

        let copy = slot(self.outgoing);
        let both = rights::READ | rights::WRITE;
        match copy.copy_from(slot(own.notification), both) {
            Ok(()) => Answer::Reply(0, Vec::new(), vec![Give::moved(self.outgoing)]),
            Err(_) => refused,
        }
    }
}
