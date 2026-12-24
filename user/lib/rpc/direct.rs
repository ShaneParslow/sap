//! Calls through the kernel: the call is the message of a CALL on the
//! object's own capability, its answer the message of the REPLY, and
//! capabilities travel beside each. The fastest way for messages of up to
//! `MAX_MESSAGE_LENGTH` words; the caller waits meanwhile.

use capnp::traits::Owned;
use sap_message::Method;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint::{self, Give};

use crate::capabilities::{Arrived, Window};
use crate::message::{self, Reply};
use crate::{Caller, Error, Gives};

/// The labels of the kernel's messages that carry calls. The kernel's own
/// answers, when what is called isn't an endpoint, have its error codes as
/// labels, all smaller.
pub mod label {
    /// The message is an RPC message: a call, or in a reply its answer.
    pub const MESSAGE: usize = 0x7270;
    /// No message here, but in the ring of the caller's channel (`Connection`):
    /// calls, or in a reply answers, there now or later.
    pub const IN_RING: usize = 0x7271;
    /// In a reply: the call wasn't taken, because answers from before it wait
    /// for room in the ring.
    pub const BUSY: usize = 0x7272;
    /// In a reply to `IN_RING`: the server has no channel to this caller.
    pub const NO_CHANNEL: usize = 0x7273;
}

/// The question of a call that is answered by the kernel's REPLY: there is no
/// other to mistake it for.
const QUESTION: u32 = 0;
/// The object that a capability is to, or that a channel was made for. Others
/// of a connection have numbers from 1 (`objects`).
pub(crate) const TARGET: u32 = 0;

/// Message words as the kernel's wrappers take them.
pub(crate) fn as_kernel_words(words: &mut [u64]) -> &mut [usize] {
    const { assert!(size_of::<usize>() == size_of::<u64>()) };
    // SAFETY: the same size and alignment, and any bits are valid for both.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), words.len()) }
}

/// An object of another process, by the capability to call it.
#[derive(Clone, Copy, Debug)]
pub struct Object {
    pub capability: usize,
    /// Where the capabilities in results arrive. They stay as long as the
    /// `Reply`.
    pub window: Window,
}

impl Object {
    /// The object at `capability`, whose results hold no capabilities.
    pub const fn new(capability: usize) -> Self {
        Object {
            capability,
            window: Window::NONE,
        }
    }
}

impl Caller for Object {
    /// Capabilities go in the order they were given, up to the first that
    /// can't: that one and those after it stay where they are, and are
    /// missing at the other side. To send any, `capability` needs the GRANT
    /// right, and to get any back GRANT_REPLY.
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        let mut gives = Gives::new();
        let len = message::write_call::<P>(words, &mut gives, QUESTION, TARGET, method, build);
        let reply = ask(self, label::MESSAGE, words, len, gives.as_slice())?;
        if reply.label != label::MESSAGE {
            return Err(Error::Kernel(sap_sys::sys::Error(reply.label)));
        }
        Reply::read(&words[..reply.len], QUESTION, reply.arrived)
    }
}

/// What came back from `ask`.
pub(crate) struct Answer {
    pub label: usize,
    pub len: usize,
    pub arrived: Arrived,
}

/// CALL `object` with the first `len` of `words` and `gives`. The reply's
/// words are in `words`.
pub(crate) fn ask(
    object: &Object,
    label: usize,
    words: &mut [u64],
    len: usize,
    gives: &[Give],
) -> Result<Answer, Error> {
    // The thread's window is the program's own; this call only borrows it.
    let window = object.window;
    let (programs, count) = endpoint::receive_window();
    endpoint::set_receive_window(SlotRef::new(window.space, window.first), window.count);
    let answer =
        endpoint::call_in_place(object.capability, label, as_kernel_words(words), len, gives);
    endpoint::set_receive_window(programs, count);

    let info = answer.map_err(Error::Kernel)?.info;
    let arrived = Arrived::new(window, info.extra_caps());
    if info.length() > words.len() {
        return Err(Error::TooLong);
    }
    Ok(Answer {
        label: info.label(),
        len: info.length(),
        arrived,
    })
}
