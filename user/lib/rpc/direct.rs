//! Calls through the kernel: the call is the message of a CALL on the
//! object's own capability, its answer the message of the REPLY, and
//! capabilities travel beside each. The fastest way for messages of up to
//! `MAX_MESSAGE_LENGTH` words; the caller waits meanwhile.

use capnp::traits::Owned;
use sap_sys::endpoint;
use sap_sys::sys::ipc_buffer;

use crate::capabilities::{Arrived, Window};
use crate::message::{self, Method, Reply};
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
/// The object a capability is to, among those of its connection: the only
/// one.
/// TODO: more objects of one connection, by number.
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
        let (len, gives) = message::write_call::<P>(words, QUESTION, TARGET, method, build);
        let reply = ask(self, label::MESSAGE, words, len, &gives)?;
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
    gives: &Gives,
) -> Result<Answer, Error> {
    // The thread's window is the program's own; this call only borrows it.
    let window = object.window;
    let buffer = ipc_buffer();
    let (space, first, count) = (
        buffer.receive_cnode,
        buffer.receive_index,
        buffer.receive_count,
    );
    endpoint::set_receive_window(window.space, window.first, window.count);
    let answer = endpoint::call_in_place(
        object.capability,
        label,
        as_kernel_words(words),
        len,
        gives.as_slice(),
    );
    endpoint::set_receive_window(space, first, count);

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
