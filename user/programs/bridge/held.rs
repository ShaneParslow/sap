//! Objects of sap's that the other machine uses, as this program holds them for it, and
//! the values of calls with them in.

use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_process::parent;
use sap_rpc::{CAPABILITY_WORDS, Exception, Field, Import, MAX_CAPABILITIES};
use sap_rt::queue::Queue;
use sap_rt::slots::{OwnedSlot, slot};
use sap_rt::sync::Mutex;

use crate::work::Event;

/// An object that the other machine uses.
pub struct Held {
    pub capability: Arc<OwnedSlot>,
    /// What it is on the channel to the first object's server, which only the thread
    /// that has the channel asks (`on_channel`).
    pub number: Mutex<Number>,
    /// Its server is that of the first object, as far as this program knows. Otherwise it
    /// is called by the kernel.
    pub is_on_channel: bool,
    events: Arc<Queue<Event>>,
}

/// What an object is on the channel.
pub enum Number {
    /// Nobody has asked for one yet.
    Unasked,
    /// This, on the channel with that number.
    Known(u64, Import),
    /// Nothing: there is no channel, or not to its server.
    None,
}

impl Held {
    /// The object that `capability` is to. Its number on the channel is given back through
    /// `events`.
    pub fn new(
        capability: Arc<OwnedSlot>,
        number: Number,
        is_on_channel: bool,
        events: &Arc<Queue<Event>>,
    ) -> Arc<Self> {
        Arc::new(Held {
            capability,
            number: Mutex::new(number),
            is_on_channel,
            events: events.clone(),
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let number = core::mem::replace(&mut *self.number.lock(), Number::None);
        if let Number::Known(channel, import) = number {
            self.events.add(Event::Unused(channel, import));
        }
    }
}

/// Params or results: the words of a struct, as `sap_message::value` has them, and the
/// capabilities in it, each with the word it goes in.
pub struct Struct<Capability> {
    pub words: Vec<u64>,
    pub capabilities: Vec<(usize, Capability)>,
}

/// A capability that goes to an object of sap's, or back to a caller there.
pub enum Outgoing {
    /// To an object of sap's.
    Held(Arc<Held>),
    /// One of this program's own, which stands for an object of the other machine's
    /// (`stubs`).
    Stub {
        badge: usize,
        capability: Arc<OwnedSlot>,
    },
}

impl Outgoing {
    /// The slot it is copied from.
    pub fn slot(&self) -> usize {
        match self {
            Outgoing::Held(held) => held.capability.number(),
            Outgoing::Stub { capability, .. } => capability.number(),
        }
    }
}

/// A capability that came from an object of sap's, or from a caller there.
pub enum Incoming {
    Held(Arc<Held>),
    /// One of this program's own came back. It is kept until it is known what it stands
    /// for, which is there for as long as any copy.
    Stub {
        badge: usize,
        _copy: OwnedSlot,
    },
}

impl Incoming {
    /// What `arrived` is, a capability in a slot of its own; `endpoint` is the one this
    /// program receives on.
    pub fn new(arrived: OwnedSlot, endpoint: usize, events: &Arc<Queue<Event>>) -> Self {
        let badge = slot(arrived.number()).badge_on(endpoint);
        match badge {
            Ok(Some(badge)) if badge < parent::ROUTE_BADGES => Incoming::Stub {
                badge,
                _copy: arrived,
            },
            // One to this program's export too: calls on it come back here.
            _ => {
                let capability = Arc::new(arrived);
                Incoming::Held(Held::new(capability, Number::None, false, events))
            }
        }
    }

    /// What `field` has, of a message through the kernel. None if nothing arrived.
    pub fn arrived(
        field: Option<Field<'_>>,
        endpoint: usize,
        events: &Arc<Queue<Event>>,
    ) -> Option<Self> {
        let arrived = OwnedSlot::take(field?.slot()?)?;
        Some(Self::new(arrived, endpoint, events))
    }
}

/// Whether `value` fits a message of `longest` words that has `around` of its own.
pub fn check_length<Capability>(
    value: &Struct<Capability>,
    around: usize,
    longest: usize,
) -> Result<(), Exception> {
    let count = value.capabilities.len();
    let length = around + value.words.len() + 1 + count * CAPABILITY_WORDS;
    match length <= longest && count <= MAX_CAPABILITIES {
        true => Ok(()),
        false => Err(Exception::failed("params longer than the object takes")),
    }
}
