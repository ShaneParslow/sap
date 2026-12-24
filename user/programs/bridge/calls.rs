//! The calls of the other machine on sap's objects: each as this program's own, with
//! params and results copied from one message to the other, whatever their types.
//!
//! There is a channel to the server of the first object, if that takes channels. Objects
//! of that server have numbers on it, which is how most of them are held here, and calls
//! on it may be as long as sap's servers take them. Other objects are capabilities, and
//! called by the kernel.
//! TODO: channels to their servers too, once there is something with objects of several.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use capnp::any_pointer;
use sap_message::Method;
use sap_process::process_slot;
use sap_remote::{Capability, Value};
use sap_rpc::{
    CALL_WORDS, CAPABILITY_WORDS, Caller, Error, Exception, Give, Import, Kind, MAX_CAPABILITIES,
    Object, Sent, Window, place_opaque,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::channels::{MAX_ANSWER, MAX_CALL, ToServer};
use sap_rt::println;
use sap_rt::slots::{self, OwnedSlot, slot};

/// Where the channel is mapped: addresses nothing else here uses.
const CHANNEL: usize = 0x3e_0000_0000;

/// For the longest call and answer.
const WORDS: usize = if MAX_CALL > MAX_ANSWER {
    MAX_CALL
} else {
    MAX_ANSWER
};

/// Params or results: a struct, and the objects in it, each with the word it goes in.
type Struct = (Vec<u64>, Vec<(usize, Rc<Held>)>);

/// This machine, as the other calls it. Its objects are what this program holds for it.
#[derive(Clone)]
pub struct Machine(Rc<RefCell<Ways>>);

/// The ways to call something.
struct Ways {
    /// Where the capabilities in results arrive.
    window: Window,
    /// The channel to the server of the first object.
    channel: ToServer,
    /// For the messages of a call.
    words: Vec<u64>,
}

/// An object that the other machine uses.
pub struct Held {
    /// Its number on a channel, and on which of those there were.
    number: Option<(u64, Import)>,
    capability: Option<Rc<OwnedSlot>>,
    machine: Machine,
}

/// What came in results: an object by its number, or by a capability.
enum Arrived {
    Number(Import),
    Capability(OwnedSlot),
}

impl Machine {
    pub fn new() -> Self {
        let window = Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_CAPABILITIES).expect("bridge: slots"),
            count: MAX_CAPABILITIES,
        };
        let channel = ToServer::new(CHANNEL, window).expect("bridge: room for a channel");
        Machine(Rc::new(RefCell::new(Ways {
            window,
            channel,
            words: vec![0; WORDS],
        })))
    }

    /// The object that `capability` is to, for a client to begin with.
    pub fn first(&self, capability: &Rc<OwnedSlot>) -> Rc<Held> {
        let ways = &mut *self.0.borrow_mut();
        // The server may have been started again, and the channel been to the last one.
        let number = ways.adopt(capability).or_else(|| {
            ways.channel.open(capability.number()).ok()?;
            ways.adopt(capability)
        });
        if number.is_none() {
            println!("no channel to the server: only short calls");
        }
        Rc::new(Held {
            number,
            capability: Some(capability.clone()),
            machine: self.clone(),
        })
    }

    /// What arrived, to be held for the other machine.
    fn hold(&self, arrived: Arrived) -> Rc<Held> {
        let (number, capability) = match arrived {
            Arrived::Number(import) => {
                let current = self.0.borrow().channel.current();
                (current.map(|current| (current, import)), None)
            }
            Arrived::Capability(capability) => (None, Some(Rc::new(capability))),
        };
        Rc::new(Held {
            number,
            capability,
            machine: self.clone(),
        })
    }
}

impl Drop for Held {
    /// Tell the server that its number is free, if there still is that channel.
    fn drop(&mut self) {
        let Some((channel, import)) = self.number.take() else {
            return;
        };
        let ways = &mut *self.machine.0.borrow_mut();
        if ways.channel.current() != Some(channel) {
            return;
        }
        let released = ways.channel.with(|connection| connection.release(import));
        if !matches!(released, Some(Ok(()))) {
            ways.channel.close();
        }
    }
}

impl Ways {
    /// A number for `capability` on the channel that is open.
    fn adopt(&mut self, capability: &OwnedSlot) -> Option<(u64, Import)> {
        let current = self.channel.current()?;
        let words = &mut self.words;
        let give = Give::copy(capability.number());
        let adopted = self
            .channel
            .with(|connection| connection.adopt(give, words))?;
        if adopted.is_err() {
            self.channel.close();
        }
        Some((current, adopted.ok()?))
    }

    /// The number of `held` on the channel that is open, if it has one.
    fn number<'h>(&self, held: &'h Held) -> Option<&'h Import> {
        let (channel, import) = held.number.as_ref()?;
        (self.channel.current() == Some(*channel)).then_some(import)
    }

    /// Call `method` of `object`: the results, and what is in them, each with the word it
    /// goes in. There may be some of the latter also if there are no results.
    fn call(
        &mut self,
        object: &Held,
        method: Method,
        params: &Struct,
    ) -> (Result<Vec<u64>, Exception>, Vec<(usize, Arrived)>) {
        let mut arrived = Vec::new();
        let results = match (self.number(object), &object.capability) {
            (Some(import), _) => self.call_on_channel(import, method, params, &mut arrived),
            (None, Some(capability)) => {
                self.call_by_kernel(capability, method, params, &mut arrived)
            }
            (None, None) => Err(gone()),
        };
        (results, arrived)
    }

    fn call_on_channel(
        &mut self,
        object: &Import,
        method: Method,
        params: &Struct,
        arrived: &mut Vec<(usize, Arrived)>,
    ) -> Result<Vec<u64>, Exception> {
        check_length(params, MAX_CALL)?;
        let (params, capabilities) = params;
        let mut gives = Vec::with_capacity(capabilities.len());
        for (word, held) in capabilities {
            let sent = match (self.number(held), &held.capability) {
                (Some(import), _) => Sent::from(import),
                (None, Some(capability)) => Give::copy(capability.number()).into(),
                (None, None) => return Err(gone()),
            };
            gives.push((*word, sent));
        }

        let words = &mut self.words;
        let called = self.channel.with(|connection| {
            let mut object = connection.object(object);
            call(&mut object, method, words, params, gives, arrived)
        });
        let results = called.ok_or_else(gone)?;
        if let Err(Failed::Call(error)) = &results
            && !matches!(error, Error::Exception(_))
        {
            self.channel.close();
        }
        results.map_err(Exception::from)
    }

    fn call_by_kernel(
        &mut self,
        object: &OwnedSlot,
        method: Method,
        params: &Struct,
        arrived: &mut Vec<(usize, Arrived)>,
    ) -> Result<Vec<u64>, Exception> {
        check_length(params, MAX_MESSAGE_LENGTH)?;
        let (params, capabilities) = params;
        // Capabilities made for the ones that have only numbers, until the call is done.
        let mut made = Vec::new();
        let mut gives = Vec::with_capacity(capabilities.len());
        for (word, held) in capabilities {
            let slot = match &held.capability {
                Some(capability) => capability.number(),
                None => {
                    made.push(self.capability(held)?);
                    made[made.len() - 1].number()
                }
            };
            gives.push((*word, Sent::from(Give::copy(slot))));
        }

        let mut object = Object {
            capability: object.number(),
            window: self.window,
        };
        let words = &mut self.words[..MAX_MESSAGE_LENGTH];
        let results = call(&mut object, method, words, params, gives, arrived);
        results.map_err(Exception::from)
    }

    /// A capability to `held`, which has a number.
    fn capability(&mut self, held: &Held) -> Result<OwnedSlot, Exception> {
        let import = self.number(held).ok_or_else(gone)?;
        let to = OwnedSlot::empty().ok_or_else(|| Exception::failed("the bridge has no slot"))?;
        let words = &mut self.words;
        let made = self
            .channel
            .with(|connection| connection.capability(import, slot(to.number()), words));
        made.ok_or_else(gone)?.map_err(Failed::Call)?;
        Ok(to)
    }
}

impl Machine {
    /// Call `method` of `object` with `params`: the results.
    pub fn call(
        &self,
        object: &Rc<Held>,
        method: Method,
        params: Value<Rc<Held>>,
    ) -> Result<Value<Rc<Held>>, Exception> {
        let mut capabilities = Vec::with_capacity(params.capabilities.len());
        for (word, capability) in params.capabilities {
            match capability {
                Capability::Ours(held) => capabilities.push((word, held)),
                // TODO: capabilities of the bridge's that stand for them.
                Capability::Theirs(_) => {
                    let reason = "sap can't call objects of the other machine's yet";
                    return Err(Exception::failed(reason));
                }
            }
        }

        let params = (params.words, capabilities);
        let (results, arrived) = self.0.borrow_mut().call(object, method, &params);
        // Held before anything else, so that they are given back if there are no results.
        let arrived = arrived.into_iter();
        let capabilities = arrived
            .map(|(word, arrived)| (word, Capability::Ours(self.hold(arrived))))
            .collect();
        Ok(Value {
            words: results?,
            capabilities,
        })
    }
}

/// Why a call brought no results.
enum Failed {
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

fn gone() -> Exception {
    Exception::new(Kind::Disconnected, "the object is gone")
}

/// Whether a call with `params` fits a message of `longest` words.
fn check_length(params: &Struct, longest: usize) -> Result<(), Exception> {
    let (words, capabilities) = params;
    let count = capabilities.len();
    let length = CALL_WORDS + words.len() + 1 + count * CAPABILITY_WORDS;
    match length <= longest && count <= MAX_CAPABILITIES {
        true => Ok(()),
        false => Err(Exception::failed("params longer than the object takes")),
    }
}

/// Call `method` of `object` with `params` and the capabilities `gives` in them, with
/// `words` for the messages: the results. What is in them is added to `arrived`.
fn call(
    object: &mut impl Caller,
    method: Method,
    words: &mut [u64],
    params: &[u64],
    gives: Vec<(usize, Sent)>,
    arrived: &mut Vec<(usize, Arrived)>,
) -> Result<Vec<u64>, Failed> {
    let mut results = vec![0; words.len()];
    let reply = object.call::<any_pointer::Owned, any_pointer::Owned>(
        method,
        words,
        |content, in_params| {
            let start = place_opaque(content, params);
            in_params.set_opaque_content(start, gives);
        },
    );
    let reply = reply.map_err(Failed::Call)?;

    let length = reply.opaque(&mut results, |field, word| {
        // One that didn't arrive is left out.
        let Some(field) = field else {
            return Ok(());
        };
        if let Some(import) = field.import() {
            arrived.push((word, Arrived::Number(import)));
        } else if let Some(capability) = field.slot().and_then(OwnedSlot::take) {
            arrived.push((word, Arrived::Capability(capability)));
        }
        Ok(())
    });
    results.truncate(length.map_err(Failed::Results)?);
    Ok(results)
}
