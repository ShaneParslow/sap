//! The calls of the other machine on sap's objects: each as this program's own, with
//! params and results copied from one message to the other, whatever their types.
//!
//! TODO: calls on channels, for params and results longer than a kernel message.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use capnp::any_pointer;
use sap_message::Method;
use sap_process::process_slot;
use sap_remote::{Objects, Value};
use sap_rpc::{
    CALL_WORDS, CAPABILITY_WORDS, Caller, Error, Exception, Give, Kind, MAX_CAPABILITIES, Object,
    Window, place_opaque,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};

/// This machine, as the other calls it: its objects are the capabilities that this
/// program holds for it.
pub struct Machine {
    /// Where the capabilities in results arrive.
    window: Window,
}

impl Machine {
    pub fn new() -> Self {
        Machine {
            window: Window {
                space: process_slot::CNODE,
                first: slots::alloc_range(MAX_CAPABILITIES).expect("bridge: slots"),
                count: MAX_CAPABILITIES,
            },
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        slots::free_range(self.window.first, self.window.count);
    }
}

impl Objects for Machine {
    type Object = Rc<OwnedSlot>;

    fn call(
        &mut self,
        object: &Rc<OwnedSlot>,
        method: Method,
        params: &Value<Rc<OwnedSlot>>,
    ) -> Result<Value<Rc<OwnedSlot>>, Exception> {
        let count = params.capabilities.len();
        let length = CALL_WORDS + params.words.len() + 1 + count * CAPABILITY_WORDS;
        if length > MAX_MESSAGE_LENGTH || count > MAX_CAPABILITIES {
            return Err(Exception::failed(
                "longer than the bridge can call with yet",
            ));
        }

        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut object = Object {
            capability: object.number(),
            window: self.window,
        };
        let reply = object.call::<any_pointer::Owned, any_pointer::Owned>(
            method,
            &mut words,
            |content, gives| {
                let start = place_opaque(content, &params.words);
                let capabilities = params.capabilities.iter();
                let capabilities =
                    capabilities.map(|(word, object)| (*word, Give::copy(object.number())));
                gives.set_opaque_content(start, capabilities);
            },
        );
        let reply = reply.map_err(why)?;

        let mut words = vec![0; MAX_MESSAGE_LENGTH];
        let mut capabilities = Vec::new();
        let length = reply.opaque(&mut words, |field, word| {
            // One that didn't arrive is left out.
            let slot = field.and_then(|field| field.slot());
            if let Some(object) = slot.and_then(OwnedSlot::take) {
                capabilities.push((word, Rc::new(object)));
            }
            Ok(())
        })?;
        words.truncate(length);
        Ok(Value {
            words,
            capabilities,
        })
    }
}

/// What the other machine hears when a call brought no results.
fn why(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        // The kernel answered: the object was revoked, or its server is gone.
        Error::Kernel(_) => Exception::new(Kind::Disconnected, "the object is gone"),
        _ => Exception::failed("an answer that makes no sense"),
    }
}
