//! What it costs the supervisor to run a component, on an account of its own:
//! the component's *overhead*. Whoever starts the component pays for it, on
//! top of the limits its description gives, which are the program's alone
//! (`crate::memory`): the program can neither use this memory nor take it
//! back, and what it may use doesn't depend on what the supervisor needs.
//!
//! It pays for:
//!
//! - the CNode with the capabilities to the objects of the component's process,
//! - the endpoint of its exports and the notification its clients signal,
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
use crate::objects::{drop_slot, make_room, new_object, new_slot, slot};
use crate::supervisor::{StartError, Supervisor};

/// log2 of how many objects a component's process may have, made from
/// 2^`process_bits` bytes: nearly all are pages, so there are no more than fit.
/// From 256, so that a small process has room for the others, to 2048.
/// TODO: larger pages, for programs of more than 8 MiB.
fn object_bits(process_bits: u8) -> usize {
    const PAGE_BITS: usize = 12;
    usize::from(process_bits)
        .saturating_sub(PAGE_BITS)
        .clamp(8, 11)
}

/// log2 of the memory for what every component costs: the CNode of
/// 2^`object_bits` slots, its endpoint and notification, and `records` bytes.
fn fixed_bits(object_bits: usize, records: usize) -> u8 {
    /// log2 of the bytes a slot takes.
    const SLOT_SIZE_BITS: usize = 6;
    /// More than the endpoint and the notification take.
    const SERVED_WITH: usize = 64;

    let slots = 1 << (object_bits + SLOT_SIZE_BITS);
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
    let entries = component.get_imports()?.len() + component.get_exports()?.len();
    let entries = entries as usize * (EACH + name.len());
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
    /// Holds the capabilities to the objects of the component's process, and
    /// log2 of its slots.
    process_objects: usize,
    object_bits: usize,
    /// The endpoint of its exports, and its notification.
    served_with: Vec<usize>,
}

impl Overhead {
    /// An account for the overhead of `component`, whose process is made from
    /// 2^`process_bits` bytes, and about which the supervisor writes down `records`
    /// bytes: a child of the account whose control is in slot `payer`, or of the
    /// supervisor's own.
    fn new(
        id: usize,
        component: &str,
        process_bits: u8,
        records: usize,
        payer: Option<usize>,
    ) -> Result<Overhead, StartError> {
        // The account's own capability, then its control's.
        let caps = slots::alloc_range(2).ok_or(StartError::Full)?;
        let object_bits = object_bits(process_bits);
        let fixed_bits = fixed_bits(object_bits, records);
        let fixed = 1 << fixed_bits;
        // One of the channels may be to the supervisor.
        let own = 1 << channels::RECORDS_BITS;
        let limit = fixed + (CHANNELS << channels::CHUNK_BITS) + own;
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
            component: Some(component.into()),
            account: caps,
            control: caps + 1,
            fixed: None,
            process_objects: 0,
            object_bits,
            served_with: Vec::new(),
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
        self.process_objects = new_object(memory, object::CNODE, self.object_bits)?;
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

    /// How many objects the component's process may have.
    pub fn most_objects(&self) -> usize {
        1 << self.object_bits
    }

    /// Slot `index` of the CNode for the process's objects.
    pub fn process_object(&self, index: usize) -> SlotRef {
        SlotRef {
            root: self.process_objects,
            index,
            depth: self.object_bits,
        }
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
        if self.process_objects != 0 {
            drop_slot(self.process_objects);
            self.process_objects = 0;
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
        let process_bits = component.get_limits()?.get_memory()?.get_process_bits();
        let records = records_of(name, component)?;
        make_room(records)?;

        let overhead = Overhead::new(self.next_overhead, name, process_bits, records, payer)?;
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
