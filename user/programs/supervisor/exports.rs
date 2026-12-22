//! Exports, the endpoints components serve, and their clients.
//!
//! The supervisor owns the exports: it makes each one's endpoint before the
//! component starts, so clients can be given capabilities to it at once,
//! and it outlives the component's instances. The server gets the receive
//! side. Each client gets a capability with a badge of its own, and the
//! server asks which component a badge stands for (`parent::CLIENT`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::component_capnp::export;
use sap_interfaces::supervisor_capnp::component;
use sap_process::{parent, process_slot};
use sap_rt::abi::object;
use sap_rt::{account, slots};

use crate::message::text;
use crate::objects::{new_badged, new_object, new_slot};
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
        };
        match self.exports.iter_mut().find(|e| e.endpoint == 0) {
            Some(gone) => *gone = export,
            None => self.exports.push(export),
        }
        Ok(())
    }

    /// Make the endpoints of the exports of `component`, one of the
    /// supervisor's own composition, from the supervisor's own memory.
    pub fn make_exports(&mut self, component: component::Reader) -> Result<(), StartError> {
        let owner = text(component.get_name())?;
        let exports = component.get_exports()?;
        check_names_differ(exports)?;
        for export in exports {
            if self.export(owner, text(export.get_name())?).is_some() {
                return Err(StartError::BadComponent);
            }
        }

        if exports.is_empty() {
            return Ok(());
        }
        let notification = new_object(self.parent.untyped, object::NOTIFICATION, 0)
            .expect("supervisor: a component's notification");
        for export in exports {
            let endpoint = new_object(self.parent.untyped, object::ENDPOINT, 0)
                .expect("supervisor: an export's endpoint");
            self.add_export(owner, export, endpoint, notification)?;
        }
        Ok(())
    }

    /// Make the endpoints of the exports of `component`, the member of
    /// runtime composition `c` with full name `name`, from the memory of the
    /// composition's payer.
    pub fn make_member_exports(
        &mut self,
        c: usize,
        name: &str,
        component: component::Reader,
    ) -> Result<(), StartError> {
        let exports = component.get_exports()?;
        check_names_differ(exports)?;
        if exports.is_empty() {
            return Ok(());
        }

        let chunk = self.endpoints_chunk(c)?;
        let notification =
            new_object(chunk, object::NOTIFICATION, 0).map_err(|_| StartError::OverLimit)?;
        self.composed_mut(c).endpoints.push(notification);
        for export in exports {
            let endpoint =
                new_object(chunk, object::ENDPOINT, 0).map_err(|_| StartError::OverLimit)?;
            self.composed_mut(c).endpoints.push(endpoint);
            self.add_export(name, export, endpoint, notification)?;
        }
        Ok(())
    }

    /// The untyped memory the endpoints and notifications of composition `c`'s
    /// members are made from: one page of its payer's account for them all,
    /// allocated the first time.
    fn endpoints_chunk(&mut self, c: usize) -> Result<usize, StartError> {
        let composed = self.composed_mut(c);
        if let Some((_, chunk)) = composed.chunk {
            return Ok(chunk);
        }

        let chunk = new_slot();
        let page = account::allocate(composed.payer, 12, process_slot::CNODE, chunk);
        let Ok(page) = page else {
            slots::free(chunk);
            return Err(StartError::OverLimit);
        };
        composed.chunk = Some((page.id, chunk));
        Ok(chunk)
    }

    /// A capability to call export `export` (by index) with a badge of its
    /// own, made for `component`, in a new slot. The caller adds the client
    /// to `Supervisor::clients` once the capability is given.
    pub fn client_cap(&mut self, export: usize, component: &str) -> (usize, Client) {
        let badge = self.next_badge;
        self.next_badge += 1;

        let cap = new_badged(self.exports[export].endpoint, CLIENT_RIGHTS, badge);
        let client = Client {
            badge,
            export,
            component: component.into(),
        };
        (cap, client)
    }

    /// Forget the exports of `components`, whose endpoints are about to be
    /// deleted, and with them every capability to them. The others keep their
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
}
