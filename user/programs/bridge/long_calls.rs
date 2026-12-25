//! Calls whose params are too long for the kernel's messages, on objects of any server that
//! takes channels: each on a channel that is opened for it, and closed after it. So nothing
//! is kept for servers that the other machine has some object of.
//!
//! They are made one after the other, as a component can have only one channel to a server
//! at a time.
//! TODO: more at once, so that a server that never answers doesn't keep the calls on others
//! waiting. That needs to know which objects have the same server.

use alloc::vec;
use alloc::vec::Vec;

use sap_rpc::{CALL_WORDS, Exception, Give};
use sap_rt::channels::{MAX_ANSWER, MAX_CALL, ToServer};
use sap_rt::slots::{OwnedSlot, slot};
use sap_rt::sync::Mutex;

use crate::by_kernel::{Arrived, Failed, copy, gone, make, no_slot, window};
use crate::held::{Struct, check_length};
use crate::work::Call;

/// Where the channel is mapped: addresses nothing else here uses.
const CHANNEL: usize = 0x3f_0000_0000;

/// For the longest call and answer.
const WORDS: usize = if MAX_CALL > MAX_ANSWER {
    MAX_CALL
} else {
    MAX_ANSWER
};

/// The channel, for the thread that makes such a call.
pub struct LongCalls(Mutex<Channel>);

struct Channel {
    /// Open only during a call.
    channel: ToServer,
    words: Vec<u64>,
}

impl LongCalls {
    /// `notification` is what threads wait on for the channel.
    pub fn new(notification: usize) -> Self {
        let calls = Mutex::new(Channel {
            channel: ToServer::new(CHANNEL, window()).expect("bridge: room for a channel"),
            words: vec![0; WORDS],
        });
        calls.set_notification(notification);
        LongCalls(calls)
    }

    /// Make `call`: the results, with a capability to every object in them.
    pub fn call(&self, call: &Call) -> Result<Struct<OwnedSlot>, Exception> {
        check_length(&call.params, CALL_WORDS, MAX_CALL)?;
        let mut calls = self.0.lock();
        let opened = calls.channel.open(call.object.capability.number());
        opened.map_err(|_| Exception::failed("params longer than the object takes"))?;

        let results = calls.call(call);
        calls.channel.close();
        results
    }
}

impl Channel {
    /// Make `call` on the channel, which is open to its object's server.
    fn call(&mut self, call: &Call) -> Result<Struct<OwnedSlot>, Exception> {
        let words = &mut self.words;
        let give = Give::copy(call.object.capability.number());
        let adopted = self
            .channel
            .with(|connection| connection.adopt(give, words));
        let object = adopted.ok_or_else(gone)?.map_err(Failed::Call)?;

        let gives = call.params.capabilities.iter();
        let gives = gives.map(|(word, sent)| (*word, copy(sent)));
        let called = self.channel.with(|connection| {
            let mut object = connection.object(&object);
            make(&mut object, call.method, words, &call.params.words, gives)
        });
        let results = called.ok_or_else(gone)??;

        // Numbers are nothing once the channel is closed.
        let mut capabilities = Vec::with_capacity(results.capabilities.len());
        for (word, arrived) in results.capabilities {
            let capability = match arrived {
                Arrived::Capability(capability) => capability,
                Arrived::Number(import) => {
                    let to = OwnedSlot::empty().ok_or_else(no_slot)?;
                    let made = self.channel.with(|connection| {
                        connection.capability(&import, slot(to.number()), words)
                    });
                    made.ok_or_else(gone)?.map_err(Failed::Call)?;
                    to
                }
            };
            capabilities.push((word, capability));
        }
        Ok(Struct {
            words: results.words,
            capabilities,
        })
    }
}
