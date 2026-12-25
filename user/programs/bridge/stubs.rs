//! Capabilities that stand for objects of the other machine's, so that programs of sap's
//! can have them and call them like any other. Each is to this program's own endpoint,
//! with a badge that says which object it is.
//!
//! The object has to be there for as long as anybody in sap has the capability. The
//! kernel doesn't say when the last copy is deleted, but it can be asked: whenever a call
//! that brought some is over, and once a second for those that were kept.
//! TODO: have the kernel signal it, if there are ever so many that asking takes long.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_process::process_slot;
use sap_remote::Import;
use sap_rpc::Exception;
use sap_rt::abi::rights;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{OwnedSlot, slot};

use crate::held::Outgoing;

/// What such a capability allows: calls, with capabilities both ways.
const RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

struct Stub {
    /// Whose object it is: the number of their connection, and what it is there.
    client: u64,
    import: Import,
    /// The one that all in sap are copies of.
    capability: Arc<OwnedSlot>,
}

/// All there are. Each has one use of its object.
pub struct Stubs {
    /// The endpoint, without a badge.
    endpoint: usize,
    stubs: BTreeMap<u64, Stub>,
    /// Their badges, by the objects.
    badges: BTreeMap<(u64, Import), u64>,
    /// The next badge. None is used twice, so that a call through one that is gone is
    /// never taken for another.
    next: u64,
}

impl Stubs {
    pub fn new(endpoint: usize) -> Self {
        Stubs {
            endpoint,
            stubs: BTreeMap::new(),
            badges: BTreeMap::new(),
            next: 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.stubs.is_empty()
    }

    /// The object that the one with `badge` stands for, and whose it is.
    pub fn object(&self, badge: u64) -> Option<(u64, Import)> {
        let stub = self.stubs.get(&badge)?;
        Some((stub.client, stub.import))
    }

    /// The one for `import` of `client`'s, if there is one.
    pub fn find(&self, client: u64, import: Import) -> Option<Outgoing> {
        let badge = *self.badges.get(&(client, import))?;
        let capability = self.stubs[&badge].capability.clone();
        Some(Outgoing::Stub { badge, capability })
    }

    /// Make one for `import` of `client`'s, which has none, and takes over a use of it.
    pub fn make(&mut self, client: u64, import: Import) -> Result<Outgoing, Exception> {
        let no_slot = || Exception::failed("the bridge has no slot");
        let made = OwnedSlot::empty().ok_or_else(no_slot)?;
        let badge = self.next;
        let endpoint = SlotRef::new(process_slot::CNODE, self.endpoint);
        let minted = slot(made.number()).mint_from(endpoint, RIGHTS, badge);
        minted.map_err(|_| Exception::failed("the bridge can't make a capability"))?;

        self.next += 1;
        let capability = Arc::new(made);
        let stub = Stub {
            client,
            import,
            capability: capability.clone(),
        };
        self.stubs.insert(badge, stub);
        self.badges.insert((client, import), badge);
        Ok(Outgoing::Stub { badge, capability })
    }

    /// Delete the one with `badge`, if there is no copy of it in sap: the object, whose
    /// use is now to be given back, and whose it is.
    pub fn delete_unused(&mut self, badge: u64) -> Option<(u64, Import)> {
        let stub = self.stubs.get(&badge)?;
        // A call that is yet to be made may have it too.
        let is_sent = Arc::strong_count(&stub.capability) > 1;
        let identity = slot(stub.capability.number()).identify();
        if is_sent || identity.is_ok_and(|identity| identity.has_children()) {
            return None;
        }
        let stub = self.stubs.remove(&badge)?;
        self.badges.remove(&(stub.client, stub.import));
        Some((stub.client, stub.import))
    }

    /// The same for all: the objects.
    pub fn delete_all_unused(&mut self) -> Vec<(u64, Import)> {
        let badges: Vec<u64> = self.stubs.keys().copied().collect();
        let unused = badges.into_iter();
        unused
            .filter_map(|badge| self.delete_unused(badge))
            .collect()
    }

    /// The connection of `client` is over: what was given of its objects is gone everywhere.
    pub fn end(&mut self, client: u64) {
        self.badges.retain(|&(owner, _), _| owner != client);
        self.stubs.retain(|_, stub| {
            if stub.client == client {
                let _ = slot(stub.capability.number()).revoke();
            }
            stub.client != client
        });
    }
}
