//! Calls on the objects of the first object's server, on a channel to it, if it takes
//! channels: they may be as long as sap's servers take them. Objects that come in the
//! results have numbers on the channel. This program holds a capability to each as well:
//! asking for one only when it is needed would wait for the server, which may be waiting
//! for what the capability is to be sent with.
//!
//! One thread has the channel, and makes these calls one after the other, as the server
//! serves them.
//! TODO: channels that stay open to other servers too, once there is something with objects
//! of several that calls them often.

use alloc::sync::Arc;
use alloc::vec;

use sap_rpc::{CALL_WORDS, Error, Exception, Give, Import, Sent};
use sap_rt::channels::{MAX_ANSWER, MAX_CALL, ToServer};
use sap_rt::println;
use sap_rt::queue::Queue;
use sap_rt::slots::{OwnedSlot, slot};

use crate::by_kernel::{Arrived, ByKernel, Failed, copy, gone, make, no_slot, window};
use crate::held::{Held, Incoming, Number, Outgoing, Struct, check_length};
use crate::long_calls::LongCalls;
use crate::work::{Call, Done, Event, Job, Jobs};

/// Where the channel is mapped: addresses nothing else here uses.
const CHANNEL: usize = 0x3e_0000_0000;

/// For the longest call and answer.
const WORDS: usize = if MAX_CALL > MAX_ANSWER {
    MAX_CALL
} else {
    MAX_ANSWER
};

/// Do one job after the other of `jobs`. `endpoint` is the one this program receives on.
pub fn work(
    jobs: &Jobs<Job>,
    long_calls: &Arc<LongCalls>,
    events: &Arc<Queue<Event>>,
    endpoint: usize,
) -> ! {
    let window = window();
    let mut caller = OnChannel {
        channel: ToServer::new(CHANNEL, window).expect("bridge: room for a channel"),
        by_kernel: ByKernel {
            window,
            words: vec![0; WORDS],
            long_calls: long_calls.clone(),
            endpoint,
            events: events.clone(),
        },
    };
    loop {
        match jobs.next() {
            Job::Call(call) => {
                let results = caller.call(&call);
                events.add(Event::Done(Done { call, results }));
            }
            Job::Release(channel, import) => caller.release(channel, import),
        }
    }
}

struct OnChannel {
    /// The channel to the server of the first object.
    channel: ToServer,
    /// For the calls it can't have.
    by_kernel: ByKernel,
}

impl OnChannel {
    /// Make `call`: the results.
    fn call(&mut self, call: &Call) -> Result<Struct<Incoming>, Exception> {
        let mut number = call.object.number.lock();
        if !self.is_known(&number) && !matches!(*number, Number::None) {
            *number = self.ask(&call.object.capability);
        }
        let Number::Known(_, import) = &*number else {
            return self.by_kernel.call(call);
        };
        check_length(&call.params, CALL_WORDS, MAX_CALL)?;

        let gives = call.params.capabilities.iter();
        let gives = gives.map(|(word, sent)| (*word, self.sent(sent, &call.object)));
        let gives: alloc::vec::Vec<(usize, Sent)> = gives.collect();
        let words = &mut self.by_kernel.words;
        let called = self.channel.with(|connection| {
            let mut object = connection.object(import);
            make(&mut object, call.method, words, &call.params.words, gives)
        });
        let results = called.ok_or_else(gone)?;
        if let Err(Failed::Call(error)) = &results
            && !matches!(error, Error::Exception(_))
        {
            self.channel.close();
        }
        self.hold(results.map_err(Exception::from)?)
    }

    /// Whether `number` is one on the channel that is open.
    fn is_known(&self, number: &Number) -> bool {
        matches!(number, Number::Known(channel, _) if self.channel.current() == Some(*channel))
    }

    /// The number of the object that `capability` is to, on the channel that is open, or
    /// a new one: the server may have been started again.
    fn ask(&mut self, capability: &OwnedSlot) -> Number {
        if let Some(number) = self.adopt(capability) {
            return number;
        }
        let opened = self.channel.open(capability.number());
        let number = match opened {
            Ok(()) => self.adopt(capability),
            Err(error) => {
                println!("no channel to a server, and so only short calls: {error:?}");
                None
            }
        };
        number.unwrap_or(Number::None)
    }

    /// A number for `capability` on the channel that is open.
    fn adopt(&mut self, capability: &OwnedSlot) -> Option<Number> {
        let current = self.channel.current()?;
        let words = &mut self.by_kernel.words;
        let give = Give::copy(capability.number());
        let adopted = self
            .channel
            .with(|connection| connection.adopt(give, words))?;
        if adopted.is_err() {
            self.channel.close();
        }
        Some(Number::Known(current, adopted.ok()?))
    }

    /// `sent` as it goes on the channel: by its number, if it has one there. `object` is
    /// what is called, whose number is locked.
    fn sent(&self, sent: &Outgoing, object: &Arc<Held>) -> Sent {
        if let Outgoing::Held(held) = sent
            && held.is_on_channel
            && !Arc::ptr_eq(held, object)
            && let number = held.number.lock()
            && let Number::Known(_, import) = &*number
            && self.is_known(&number)
        {
            return Sent::from(import);
        }
        copy(sent)
    }

    /// What `results` have, to be held for the other machine.
    fn hold(&mut self, results: Struct<Arrived>) -> Result<Struct<Incoming>, Exception> {
        let mut capabilities = alloc::vec::Vec::with_capacity(results.capabilities.len());
        let mut failed = None;
        for (word, arrived) in results.capabilities {
            let (endpoint, events) = (self.by_kernel.endpoint, &self.by_kernel.events);
            let incoming = match arrived {
                Arrived::Capability(arrived) => Incoming::new(arrived, endpoint, events),
                Arrived::Number(import) => match self.hold_number(import) {
                    Ok(held) => Incoming::Held(held),
                    // The others have to be given back all the same.
                    Err(exception) => {
                        failed = Some(exception);
                        continue;
                    }
                },
            };
            capabilities.push((word, incoming));
        }
        match failed {
            Some(exception) => Err(exception),
            None => Ok(Struct {
                words: results.words,
                capabilities,
            }),
        }
    }

    /// The object that `import` is on the channel, with a capability to it.
    fn hold_number(&mut self, import: Import) -> Result<Arc<Held>, Exception> {
        let current = self.channel.current().ok_or_else(gone)?;
        let words = &mut self.by_kernel.words;
        let made = OwnedSlot::empty().ok_or_else(no_slot).and_then(|to| {
            let made = self
                .channel
                .with(|connection| connection.capability(&import, slot(to.number()), words));
            made.ok_or_else(gone)?.map_err(Failed::Call)?;
            Ok(to)
        });
        match made {
            Ok(capability) => {
                let number = Number::Known(current, import);
                let events = &self.by_kernel.events;
                Ok(Held::new(Arc::new(capability), number, true, events))
            }
            Err(exception) => {
                self.release(current, import);
                Err(exception)
            }
        }
    }

    /// Tell the server that `import` isn't in use any more, if `channel` is still open.
    fn release(&mut self, channel: u64, import: Import) {
        if self.channel.current() != Some(channel) {
            return;
        }
        let released = self.channel.with(|connection| connection.release(import));
        if !matches!(released, Some(Ok(()))) {
            self.channel.close();
        }
    }
}
