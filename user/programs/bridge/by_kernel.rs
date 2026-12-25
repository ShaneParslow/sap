//! Calls on sap's objects through the kernel, with params and results copied from one
//! message to the other, whatever their types. The thread that makes one waits for the
//! answer. It makes those that are too long for that too (`long_calls`).
//!
//! TODO: give up a call once the other machine is gone, as a server that never answers
//! keeps a thread of this program's.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use capnp::any_pointer;
use sap_process::process_slot;
use sap_rpc::{
    CALL_WORDS, Caller, Error, Exception, Give, Import, Kind, MAX_CAPABILITIES, Method, Object,
    Reply, Sent, Window, place_opaque,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::queue::Queue;
use sap_rt::slots::{self, OwnedSlot};

use crate::held::{Incoming, Outgoing, Struct, check_length};
use crate::long_calls::LongCalls;
use crate::work::{Call, Done, Event, Jobs};

/// Slots for the capabilities in results to arrive in. They stay the caller's.
pub fn window() -> Window {
    Window {
        space: process_slot::CNODE,
        first: slots::alloc_range(MAX_CAPABILITIES).expect("bridge: slots"),
        count: MAX_CAPABILITIES,
    }
}

/// Make one call after the other of `calls`. `endpoint` is the one this program receives
/// on.
pub fn work(
    calls: &Jobs<Call>,
    long_calls: &Arc<LongCalls>,
    events: &Arc<Queue<Event>>,
    endpoint: usize,
) -> ! {
    let mut caller = ByKernel {
        long_calls: long_calls.clone(),
        window: window(),
        words: vec![0; MAX_MESSAGE_LENGTH],
        endpoint,
        events: events.clone(),
    };
    loop {
        let call = calls.next();
        let results = caller.call(&call);
        events.add(Event::Done(Done { call, results }));
    }
}

/// What a thread needs to call objects.
pub struct ByKernel {
    /// For the calls that the kernel's messages have no room for.
    pub long_calls: Arc<LongCalls>,
    /// Where the capabilities in results arrive.
    pub window: Window,
    /// For the messages of a call.
    pub words: Vec<u64>,
    pub endpoint: usize,
    pub events: Arc<Queue<Event>>,
}

impl ByKernel {
    /// Make `call`: the results.
    pub fn call(&mut self, call: &Call) -> Result<Struct<Incoming>, Exception> {
        if check_length(&call.params, CALL_WORDS, MAX_MESSAGE_LENGTH).is_err() {
            let results = self.long_calls.call(call)?;
            return Ok(self.incoming(results.words, results.capabilities));
        }
        let capabilities = call.params.capabilities.iter();
        let gives = capabilities.map(|(word, sent)| (*word, copy(sent)));

        let mut object = Object {
            capability: call.object.capability.number(),
            window: self.window,
        };
        let words = &mut self.words[..MAX_MESSAGE_LENGTH];
        let results = make(&mut object, call.method, words, &call.params.words, gives);
        let results = results.map_err(Exception::from)?;

        let capabilities = results.capabilities.into_iter();
        let arrived = capabilities.filter_map(|(word, arrived)| match arrived {
            Arrived::Capability(arrived) => Some((word, arrived)),
            Arrived::Number(_) => None,
        });
        Ok(self.incoming(results.words, arrived))
    }

    /// Results of these `words`, with the capabilities that `arrived`.
    fn incoming(
        &self,
        words: Vec<u64>,
        arrived: impl IntoIterator<Item = (usize, OwnedSlot)>,
    ) -> Struct<Incoming> {
        let incoming = |arrived| Incoming::new(arrived, self.endpoint, &self.events);
        let arrived = arrived.into_iter();
        Struct {
            words,
            capabilities: arrived
                .map(|(word, arrived)| (word, incoming(arrived)))
                .collect(),
        }
    }
}

/// A copy of `sent` for the message.
pub fn copy(sent: &Outgoing) -> Sent {
    Give::copy(sent.slot()).into()
}

/// What came in results: an object by its number on the channel, or a capability.
pub enum Arrived {
    Number(Import),
    Capability(OwnedSlot),
}

/// Why a call brought no results.
pub enum Failed {
    Call(Error),
    Results(Exception),
}

impl From<Failed> for Exception {
    /// What the other machine hears.
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Results(exception) | Failed::Call(Error::Exception(exception)) => exception,
            // The kernel answered, or nobody did: the object was revoked, or its server
            // is gone.
            Failed::Call(Error::Kernel(_) | Error::Closed) => gone(),
            Failed::Call(_) => Exception::failed("an answer that makes no sense"),
        }
    }
}

pub fn no_slot() -> Exception {
    Exception::failed("the bridge has no slot")
}

pub fn gone() -> Exception {
    Exception::new(Kind::Disconnected, "the object is gone")
}

/// Call `method` of `object` with `params` and the capabilities `gives` in them, with
/// `words` for the messages: the results.
pub fn make(
    object: &mut impl Caller,
    method: Method,
    words: &mut [u64],
    params: &[u64],
    gives: impl IntoIterator<Item = (usize, Sent)>,
) -> Result<Struct<Arrived>, Failed> {
    let longest = words.len();
    let reply = object.call::<any_pointer::Owned, any_pointer::Owned>(
        method,
        words,
        |content, in_params| {
            let start = place_opaque(content, params);
            in_params.set_opaque_content(start, gives);
        },
    );
    read(&reply.map_err(Failed::Call)?, longest).map_err(Failed::Results)
}

/// The results in `reply`, a message of at most `longest` words.
fn read(
    reply: &Reply<'_, any_pointer::Owned>,
    longest: usize,
) -> Result<Struct<Arrived>, Exception> {
    let mut words = vec![0; longest];
    let mut capabilities = Vec::new();
    let length = reply.opaque(&mut words, |field, word| {
        // One that didn't arrive is left out.
        let Some(field) = field else {
            return Ok(());
        };
        if let Some(import) = field.import() {
            capabilities.push((word, Arrived::Number(import)));
        } else if let Some(arrived) = field.slot().and_then(OwnedSlot::take) {
            capabilities.push((word, Arrived::Capability(arrived)));
        }
        Ok(())
    })?;
    words.truncate(length);
    Ok(Struct {
        words,
        capabilities,
    })
}
