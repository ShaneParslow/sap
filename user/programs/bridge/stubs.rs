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
    import: Import,
    /// The one that all in sap are copies of.
    capability: Arc<OwnedSlot>,
}

/// Those of one connection. Each has one use of its object.
pub struct Stubs {
    /// The endpoint, without a badge.
    endpoint: usize,
    stubs: BTreeMap<usize, Stub>,
    badges: BTreeMap<Import, usize>,
    /// The next badge. None is used twice, so that a call through one that is gone is
    /// never taken for another.
    next: usize,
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

    /// The object that the one with `badge` stands for.
    pub fn import(&self, badge: usize) -> Option<Import> {
        self.stubs.get(&badge).map(|stub| stub.import)
    }

    /// The one for `import`, if there is one.
    pub fn find(&self, import: Import) -> Option<Outgoing> {
        let badge = *self.badges.get(&import)?;
        let capability = self.stubs[&badge].capability.clone();
        Some(Outgoing::Stub { badge, capability })
    }

    /// Make one for `import`, which has none, and takes over a use of it.
    pub fn make(&mut self, import: Import) -> Result<Outgoing, Exception> {
        let no_slot = || Exception::failed("the bridge has no slot");
        let made = OwnedSlot::empty().ok_or_else(no_slot)?;
        let badge = self.next;
        let endpoint = SlotRef::new(process_slot::CNODE, self.endpoint);
        let minted = slot(made.number()).mint_from(endpoint, RIGHTS, badge);
        minted.map_err(|_| Exception::failed("the bridge can't make a capability"))?;

        self.next += 1;
        let capability = Arc::new(made);
        let stub = Stub {
            import,
            capability: capability.clone(),
        };
        self.stubs.insert(badge, stub);
        self.badges.insert(import, badge);
        Ok(Outgoing::Stub { badge, capability })
    }

    /// Delete the one with `badge`, if there is no copy of it in sap: the object, whose
    /// use is now to be given back.
    pub fn delete_unused(&mut self, badge: usize) -> Option<Import> {
        let stub = self.stubs.get(&badge)?;
        // A call that is yet to be made may have it too.
        let is_sent = Arc::strong_count(&stub.capability) > 1;
        let identity = slot(stub.capability.number()).identify();
        if is_sent || identity.is_ok_and(|identity| identity.has_children()) {
            return None;
        }
        let stub = self.stubs.remove(&badge)?;
        self.badges.remove(&stub.import);
        Some(stub.import)
    }

    /// The same for all: the objects.
    pub fn delete_all_unused(&mut self) -> Vec<Import> {
        let badges: Vec<usize> = self.stubs.keys().copied().collect();
        let unused = badges.into_iter();
        unused
            .filter_map(|badge| self.delete_unused(badge))
            .collect()
    }

    /// The connection is over: what was given of them is gone everywhere.
    pub fn end(&mut self) {
        self.badges.clear();
        for stub in core::mem::take(&mut self.stubs).into_values() {
            let _ = slot(stub.capability.number()).revoke();
        }
    }
}
