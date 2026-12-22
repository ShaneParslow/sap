//! Calls through the kernel: the call is the message of a CALL on the
//! object's own capability, its answer the message of the REPLY, and
//! capabilities travel beside each. The fastest way for messages of up to
//! `MAX_MESSAGE_LENGTH` words; the caller waits meanwhile.

use capnp::traits::Owned;
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::abi::syscall::recv_source;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;
use sap_sys::sys::ipc_buffer;

use crate::capabilities::{Arrived, Window};
use crate::message::{self, Answer, Answered, Method, Reply, Request};
use crate::{Caller, Error, Exception, Gives};

/// The label of a message that is an RPC message. The kernel's own answers,
/// when what is called isn't an endpoint, have its error codes as labels, all
/// smaller.
pub const LABEL: usize = 0x7270;

/// The question of a call that is answered by the kernel's REPLY: there is no
/// other to mistake it for.
const QUESTION: u32 = 0;
/// The object a capability is to, among those of its connection: the only
/// one.
const TARGET: u32 = 0;

/// Message words as the kernel's wrappers take them.
fn as_kernel_words(words: &mut [u64]) -> &mut [usize] {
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

        // The thread's window is the program's own; this call only borrows it.
        let buffer = ipc_buffer();
        let (space, first, count) = (
            buffer.receive_cnode,
            buffer.receive_index,
            buffer.receive_count,
        );
        endpoint::set_receive_window(self.window.space, self.window.first, self.window.count);
        let answer = endpoint::call_in_place(
            self.capability,
            LABEL,
            as_kernel_words(words),
            len,
            gives.as_slice(),
        );
        endpoint::set_receive_window(space, first, count);

        let info = answer.map_err(Error::Kernel)?.info;
        let arrived = Arrived::new(self.window, info.extra_caps());
        if info.label() != LABEL {
            return Err(Error::Kernel(sap_sys::sys::Error(info.label())));
        }
        if info.length() > words.len() {
            return Err(Error::TooLong);
        }
        Reply::read(&words[..info.length()], QUESTION, arrived)
    }
}

/// A server's side: an endpoint whose badged capabilities are its objects.
/// Calls are served one at a time.
/// TODO: answering a call later, with a reply object for each still open.
#[derive(Clone, Copy, Debug)]
pub struct Listener {
    /// The capability to receive on.
    pub endpoint: usize,
    /// A reply object.
    pub reply: usize,
    /// The process's root CNode, where the capabilities given in answers are.
    pub space: usize,
    /// Where the capabilities in params arrive. What `serve` leaves there is
    /// deleted once the call is answered.
    pub window: Window,
}

impl Listener {
    /// Answer every call with what `serve` makes of it, until receiving
    /// fails, and say why it did.
    pub fn run(
        &self,
        mut serve: impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> sap_sys::sys::Error {
        let mut words = [0u64; MAX_MESSAGE_LENGTH];
        let mut answer = [0u64; MAX_MESSAGE_LENGTH];
        endpoint::set_receive_window(self.window.space, self.window.first, self.window.count);

        let mut next = endpoint::recv(self.endpoint, self.reply, as_kernel_words(&mut words));
        loop {
            let message = match next {
                Ok(message) => message,
                Err(error) => return error,
            };
            // TODO: a signal of the thread's notification, once a server has
            // something to do besides calls.
            if message.source != recv_source::MESSAGE {
                next = endpoint::recv(self.endpoint, self.reply, as_kernel_words(&mut words));
                continue;
            }

            let arrived = Arrived::new(self.window, message.info.extra_caps());
            let body = &words[..message.info.length()];
            let request = (message.info.label() == LABEL)
                .then(|| Request::read(body, TARGET, message.badge, arrived.received()))
                .flatten();
            let answered = match &request {
                Some(request) => serve(request, Answer::new(&mut answer, request.question())),
                None => {
                    let exception = Exception::failed("not a call on this object");
                    Answer::new(&mut answer, QUESTION).exception(&exception)
                }
            };
            next = self.reply(answered, arrived, &mut answer, &mut words);
        }
    }

    /// Reply to the last call with the answer in `answer`, delete what is
    /// left of the capabilities that `arrived` with it, and receive the next.
    fn reply(
        &self,
        answered: Answered,
        arrived: Arrived,
        answer: &mut [u64],
        words: &mut [u64],
    ) -> Result<endpoint::Received, sap_sys::sys::Error> {
        let answer = &as_kernel_words(answer)[..answered.len];
        let words = as_kernel_words(words);
        let (endpoint, reply) = (self.endpoint, self.reply);

        let gives = answered.gives.as_slice();
        if gives.is_empty() {
            drop(arrived);
            return endpoint::reply_recv(endpoint, reply, LABEL, answer, &[], words);
        }

        // The answer may give capabilities that arrived with the call, so
        // those stay until it is sent.
        let _ = endpoint::reply(reply, LABEL, answer, gives);
        for give in gives.iter().filter(|give| give.moved) {
            // Still there if the caller had no room for it.
            let _ = SlotRef::new(self.space, give.cptr).delete();
        }
        drop(arrived);
        endpoint::recv(endpoint, reply, words)
    }
}
