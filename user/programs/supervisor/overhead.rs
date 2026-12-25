//! What it costs the supervisor to run a component, on an account of its own:
//! the component's *overhead*. Whoever starts the component pays for it, on
//! top of the limits its description gives, which are the program's alone
//! (`crate::memory`): the program can neither use this memory nor take it
//! back, and what it may use doesn't depend on what the supervisor needs.
//!
//! It pays for:
//!
//! - the CNode that the component's capabilities wait in for the loader (`Given`),
//! - the endpoint of its exports and the notification its clients and the supervisor
//!   signal,
//! - what the supervisor writes down about it,
//! - the channels it opens, as a client (`crate::channels`).
//!
//! It is there from when the component is added until it is gone for good, and
//! after that while a server still uses a channel the component opened. Then
//! it holds only that. If the component that started this one is gone too, its
//! account has moved up to whoever started that
//! (`AccountControl.child` in `interfaces/system/memory.capnp`).
//!
//! What the supervisor writes down is on its own heap, where nobody can take it
//! away; as much is set aside here, and not used. So there is no number of
//! components or channels at which the supervisor is full: whoever wants more pays
//! for more. A runtime composition is paid for in the same way (`Records`).
//! TODO: cut off a server that never lets go of a channel, once one does: it keeps
//! the memory of a client that is gone. But losing the memory ends the server too,
//! and one that is only busy for long looks the same.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::supervisor_capnp::component;
use sap_process::process_slot;
use sap_rt::abi::object;
use sap_rt::cnode::SlotRef;
use sap_rt::{account, slots};

use crate::channels;
use crate::launch::routes;
use crate::objects::{drop_slot, make_room, new_object, new_slot, slot};
use crate::supervisor::{StartError, Supervisor};

/// Where the capabilities of a component are put for its process: a CNode, by the slot of
/// the supervisor's capability to it. It is empty again once the loader has taken them.
#[derive(Clone, Copy)]
pub struct Given {
    pub cnode: usize,
    /// log2 of its slots.
    pub radix: usize,
    /// How many of the capabilities are imports, and whether there is one more, to read
    /// the image with.
    pub imports: usize,
    pub has_image: bool,
}

impl Given {
    /// Those that aren't: to its parent, and to its account.
    const OWN: usize = 2;

    /// Its slot `index`.
    pub fn slot(&self, index: usize) -> SlotRef {
        SlotRef {
            root: self.cnode,
            index,
            depth: self.radix,
        }
    }
}

/// log2 of the memory for what every component costs: the CNode of 2^`radix` slots
/// for what it is given, its endpoint and notification, and `records` bytes.
fn fixed_bits(radix: usize, records: usize) -> u8 {
    /// log2 of the bytes a slot takes.
    const SLOT_SIZE_BITS: usize = 6;
    /// More than the endpoint and the notification take.
    const SERVED_WITH: usize = 64;

    let slots = 1 << (radix + SLOT_SIZE_BITS);
    let size: usize = slots + SERVED_WITH + records;
    size.next_power_of_two().ilog2() as u8
}

/// How many bytes the supervisor writes down about `component`, whose full name is
/// `name`, at most: rather too many than too few, as the heap needs some more.
fn records_of(name: &str, component: component::Reader) -> Result<usize, StartError> {
    /// The entries of the supervisor's tables that a component has one of, and
    /// slots for its capabilities.
    const COMPONENT: usize = 2048;
    /// The entry for an export or a client, without the names in it, and a slot.
    const EACH: usize = 256;

    // Twice, while it starts.
    let descriptions = 2 * 8 * component.total_size()?.word_count as usize;
    let entries = routes(component)?.count() + component.get_exports()?.len() as usize;
    let entries = entries * (EACH + name.len());
    Ok(COMPONENT + 4 * name.len() + 2 * descriptions + entries)
}

/// How many channels a component may have open as a client, at most. They
/// aren't reserved: without one, calls go through the kernel.
const CHANNELS: u64 = 4;

/// A component's overhead account, and what is made from it. Capabilities are
/// named by their slots.
pub struct Overhead {
    /// Its number, by which the component's channels name it.
    pub id: usize,
    /// The component's full name, while it is there.
    component: Option<String>,
    /// The account, and its control.
    pub account: usize,
    control: usize,
    /// The memory for what every component costs, while it is there: its id
    /// and slot.
    fixed: Option<(u64, usize)>,
    pub given: Given,
    /// The endpoint of its exports, and its notification.
    served_with: Vec<usize>,
    /// The notification among those, of a component that has no exports.
    notification: Option<usize>,
}

impl Overhead {
    /// An account for the overhead of `component`, whose full name is `name`, and about
    /// which the supervisor writes down `records` bytes: a child of the account whose
    /// control is in slot `payer`, or of the supervisor's own.
    fn new(
        id: usize,
        name: &str,
        component: component::Reader,
        records: usize,
        payer: Option<usize>,
    ) -> Result<Overhead, StartError> {
        let imports = component.get_imports()?.len() as usize;
        let given = Given::OWN + routes(component)?.count();
        let radix = given.next_power_of_two().ilog2() as usize;
        let fixed_bits = fixed_bits(radix, records);
        let fixed = 1 << fixed_bits;
        // One of the channels may be to the supervisor.
        let own = 1 << channels::RECORDS_BITS;
        let limit = fixed + (CHANNELS << channels::CHUNK_BITS) + own;

        // The account's own capability, then its control's.
        let caps = slots::alloc_range(2).ok_or(StartError::Full)?;
        let made = match payer {
            Some(payer) => account::child_by_control(payer, fixed, limit, slot(caps)),
            None => account::child(process_slot::ACCOUNT, fixed, limit, slot(caps)),
        };
        if made.is_err() {
            slots::free_range(caps, 2);
            return Err(StartError::OverLimit);
        }

        let mut overhead = Overhead {
            id,
            component: Some(name.into()),
            account: caps,
            control: caps + 1,
            fixed: None,
            given: Given {
                cnode: 0,
                radix,
                imports,
                has_image: component.has_image(),
            },
            served_with: Vec::new(),
            notification: None,
        };
        if let Err(error) = overhead.make_fixed(fixed_bits) {
            overhead.end();
            return Err(error);
        }
        Ok(overhead)
    }

    /// Take the memory for what every component costs, 2^`bits` bytes, and make the
    /// CNode.
    fn make_fixed(&mut self, bits: u8) -> Result<(), StartError> {
        let memory = new_slot()?;
        let chunk = account::allocate(self.account, bits, slot(memory));
        let Ok(chunk) = chunk else {
            slots::free(memory);
            return Err(StartError::OverLimit);
        };
        self.fixed = Some((chunk.id, memory));
        self.given.cnode = new_object(memory, object::CNODE, self.given.radix)?;
        Ok(())
    }

    /// Make an endpoint or a notification from it, which goes with the
    /// component.
    pub fn make(&mut self, object_type: usize) -> Result<usize, StartError> {
        let (_, memory) = self.fixed.ok_or(StartError::OverLimit)?;
        let made = new_object(memory, object_type, 0)?;
        self.served_with.push(made);
        Ok(made)
    }

    /// The notification of a component that has no exports, made the first time.
    pub fn notification(&mut self) -> Result<usize, StartError> {
        if let Some(notification) = self.notification {
            return Ok(notification);
        }
        let made = self.make(object::NOTIFICATION)?;
        self.notification = Some(made);
        Ok(made)
    }

    /// The component is gone for good: free everything but its channels.
    fn end_component(&mut self) {
        self.component = None;
        if let Some((id, memory)) = self.fixed.take() {
            let _ = account::release(self.account, id);
            drop_slot(memory);
        }
        for object in self.served_with.drain(..) {
            drop_slot(object);
        }
        if self.given.cnode != 0 {
            drop_slot(self.given.cnode);
            self.given.cnode = 0;
        }
    }

    /// End the account.
    fn end(&mut self) {
        self.end_component();
        let _ = account::destroy(self.control);
        for cap in [self.account, self.control] {
            let _ = slot(cap).delete();
        }
        slots::free_range(self.account, 2);
    }
}

/// What the supervisor writes down about a runtime composition, besides its members:
/// as much memory set aside on an account of its own. Its field is the slot of the
/// account's capability, and its control's is the next one.
pub struct Records(usize);

impl Records {
    /// More than the entry of a composition takes, with the slots for the
    /// capabilities passed for it and those to it.
    const SIZE: u64 = 4096;

    /// Have the account whose control is in slot `payer` pay for a composition.
    pub fn new(payer: usize) -> Result<Records, StartError> {
        make_room(Self::SIZE as usize)?;
        let caps = slots::alloc_range(2).ok_or(StartError::Full)?;
        match account::child_by_control(payer, Self::SIZE, Self::SIZE, slot(caps)) {
            Ok(()) => Ok(Records(caps)),
            Err(_) => {
                slots::free_range(caps, 2);
                Err(StartError::OverLimit)
            }
        }
    }

    /// The composition is forgotten.
    pub fn end(self) {
        let Records(caps) = self;
        let _ = account::destroy(caps + 1);
        for cap in [caps, caps + 1] {
            let _ = slot(cap).delete();
        }
        slots::free_range(caps, 2);
    }
}

impl Supervisor {
    /// Make the overhead account of `component`, whose full name is `name`: a
    /// child of the account whose control is in slot `payer`, or of the
    /// supervisor's.
    pub fn new_overhead(
        &mut self,
        name: &str,
        component: component::Reader,
        payer: Option<usize>,
    ) -> Result<(), StartError> {
        let records = records_of(name, component)?;
        make_room(records)?;

        let overhead = Overhead::new(self.next_overhead, name, component, records, payer)?;
        self.next_overhead += 1;
        self.overheads.push(overhead);
        Ok(())
    }

    /// The overhead of `component`, which was added and isn't gone.
    pub fn overhead(&mut self, component: &str) -> Result<&mut Overhead, StartError> {
        let mut overheads = self.overheads.iter_mut();
        overheads
            .find(|overhead| overhead.component.as_deref() == Some(component))
            .ok_or(StartError::BadComponent)
    }

    /// `component` is gone for good, with its exports.
    pub fn end_overhead(&mut self, component: &str) {
        if let Ok(overhead) = self.overhead(component) {
            overhead.end_component();
        }
        self.free_overheads();
    }

    /// End the overhead accounts nothing uses any more.
    pub fn free_overheads(&mut self) {
        let channels = &self.channels;
        self.overheads.retain_mut(|overhead| {
            let is_used = overhead.component.is_some()
                || channels.iter().any(|channel| channel.payer == overhead.id);
            if !is_used {
                overhead.end();
            }
            is_used
        });
    }
}
