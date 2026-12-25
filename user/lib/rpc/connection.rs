//! Calls over a channel, the caller's side: messages of any length the
//! server's buffer holds, and up to `OPEN_CALLS` calls open at once.
//!
//! A call goes into the ring, and so does its answer, matched by the number
//! of its question. If the caller waits for the answer anyway, the kernel's
//! CALL is worth it: a short call goes in the CALL itself, and for a longer
//! one an empty CALL lets the server run on the caller's time. An answer too
//! long for the REPLY to a short call is in the ring too. The server
//! takes what is in the ring before a call that came in a CALL, so calls are
//! served in the order they were made, whichever way each went.
//!
//! Nothing ends a kernel's CALL before the server replies. So with a deadline
//! (`Connection::set_deadline`) calls go through the ring alone.

use core::marker::PhantomData;

use capnp::traits::Owned;
use sap_channel::{Channel, Give, Message, Received};
use sap_message::{Method, as_bytes};
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::cnode::SlotRef;

use crate::capabilities::{Arrived, Window};
use crate::connection_capnp::connection as methods;
use crate::direct::{self, Object, TARGET, label};
use crate::message::{self, Reply, as_words};
use crate::objects::{ADOPT, CAPABILITY, INTERFACE};
use crate::{Caller, Error, Gives, Sent, Start};

/// How many calls started and not waited for a connection holds.
pub const OPEN_CALLS: usize = 8;

/// The kind of a channel's messages that are RPC messages.
pub(crate) const KIND: u32 = 1;

/// The words of a message that releases an object.
pub(crate) const RELEASE_WORDS: usize = 8;

/// Where answers are kept that arrive before anyone waits for them: each open
/// call has an equal part. What doesn't fit its part is lost, and waiting for
/// it says so.
pub struct Stash<'b> {
    pub words: &'b mut [u64],
    pub window: Window,
}

impl Stash<'_> {
    /// None: for a connection on which every call is waited for.
    pub fn none() -> Self {
        Stash {
            words: &mut [],
            window: Window::NONE,
        }
    }

    /// The part of open call `i`.
    fn part(&mut self, i: usize) -> (&mut [u64], Window) {
        let len = self.words.len() / OPEN_CALLS;
        let count = self.window.count / OPEN_CALLS;
        let window = Window {
            first: self.window.first + i * count,
            count,
            ..self.window
        };
        (&mut self.words[i * len..][..len], window)
    }
}

/// A call started, whose answer `Connection::wait` waits for. One never waited
/// for stays open as long as the connection.
/// TODO: giving it up, with Cap'n Proto's `Finish`.
#[must_use = "a call stays open until it is waited for"]
#[derive(Debug)]
pub struct Question<R> {
    pub(crate) number: u32,
    pub(crate) results: PhantomData<R>,
}

/// An object of the server's that this end of a connection may use, by its
/// number there, which means nothing elsewhere. The server has a place for each
/// until the connection ends or `Connection::release` gets it.
#[must_use = "the server keeps a place for it until it is released"]
#[derive(Debug, PartialEq, Eq)]
pub struct Import(pub(crate) u32);

/// An open call.
struct Open {
    question: u32,
    /// Its answer, once it is in the call's part of the stash: its length, and
    /// the capabilities with it.
    answer: Option<Result<(usize, Received), Error>>,
}

/// The caller's side of a channel to a server.
pub struct Connection<'b> {
    channel: Channel<'b>,
    /// To call the server through the kernel, if it is one that listens for
    /// both (`Listener`), and where the capabilities in results arrive. As
    /// long as a `Reply` holds some, the next one's have no room.
    server: Object,
    stash: Stash<'b>,
    open: [Option<Open>; OPEN_CALLS],
    next_question: u32,
}

impl<'b> Connection<'b> {
    /// A connection over `channel`, to the server that `server` calls, or, if
    /// that is the null slot, one that only listens to the channel.
    pub fn new(channel: Channel<'b>, server: Object, stash: Stash<'b>) -> Self {
        Connection {
            channel,
            server,
            stash,
            open: [const { None }; OPEN_CALLS],
            next_question: 1,
        }
    }

    /// Give up on the server once the time is `deadline`, with
    /// `Error::TimedOut`, in all calls until another is set; wait for it as long
    /// as it takes if there is none. The channel needs a timer
    /// (`Channel::timed`).
    ///
    /// The server may do what it was asked all the same, or later. An answer that
    /// comes too late is dropped, and the connection goes on, unless the call was
    /// sent only in part: then every later one says `Error::Closed`.
    ///
    /// TODO: with `Finish`, give back the objects in an answer that is dropped:
    /// the server has a place for each until the connection ends.
    pub fn set_deadline(&mut self, deadline: Option<u64>) {
        self.channel.set_deadline(deadline);
    }

    /// The object that `capability` is to, a capability to this connection's
    /// server, to call and pass on it. `words` is the memory for the messages.
    pub fn adopt(&mut self, capability: Give, words: &mut [u64]) -> Result<Import, Error> {
        let method = Method {
            interface: INTERFACE,
            ordinal: ADOPT,
        };
        let reply = self.call::<methods::adopt_params::Owned, methods::adopt_results::Owned>(
            method,
            words,
            |params, gives| gives.set(params.into_reader(), 0, capability),
        )?;
        let object = reply.capabilities().import(reply.get()?, 0);
        object.ok_or(Error::Malformed)
    }

    /// A capability to `object`, which came in an answer, moved into the empty
    /// slot `to`: to pass to others than its server.
    pub fn capability(
        &mut self,
        object: &Import,
        to: SlotRef,
        words: &mut [u64],
    ) -> Result<(), Error> {
        let method = Method {
            interface: INTERFACE,
            ordinal: CAPABILITY,
        };
        let space = self.server.window.space;
        let reply = self
            .call::<methods::capability_params::Owned, methods::capability_results::Owned>(
                method,
                words,
                |params, gives| gives.set(params.into_reader(), 0, Sent::from(object)),
            )?;
        let arrived = reply.capabilities().get(reply.get()?, 0);
        let arrived = arrived.ok_or(Error::Malformed)?;
        to.move_from(SlotRef::new(space, arrived))
            .map_err(Error::Kernel)
    }

    /// Say that `object` isn't used any more. Doesn't wait for the server.
    pub fn release(&mut self, object: Import) -> Result<(), Error> {
        let mut words = [0; RELEASE_WORDS];
        let len = message::write_release(&mut words, object.0);
        self.send(0, &words[..len], &[])
    }

    /// The object `.0`, to call it on this connection.
    pub fn object<'c>(&'c mut self, object: &Import) -> OnConnection<'c, 'b> {
        OnConnection {
            connection: self,
            target: object.0,
        }
    }

    /// The results of a call started before, waiting for them, in `words`.
    pub fn wait<'m, R: Owned>(
        &mut self,
        question: Question<R>,
        words: &'m mut [u64],
    ) -> Result<Reply<'m, R>, Error> {
        self.answer(question.number, words)
    }

    /// A number for the next question.
    fn number(&mut self) -> u32 {
        let number = self.next_question;
        // 0 is for calls that aren't a connection's.
        self.next_question = number.checked_add(1).unwrap_or(1);
        number
    }

    /// Send the call in `words` through the ring, keeping the answers that
    /// arrive meanwhile.
    fn send(&mut self, question: u32, words: &[u64], gives: &[Give]) -> Result<(), Error> {
        let Connection {
            channel,
            stash,
            open,
            ..
        } = self;
        let id = u64::from(question);
        channel.send_receiving(KIND, id, as_bytes(words), gives, |message| {
            keep(open, stash, message);
        })?;
        Ok(())
    }

    /// Wait for the answer to `question`, keeping the others that arrive.
    fn answer<'m, R: Owned>(
        &mut self,
        question: u32,
        words: &'m mut [u64],
    ) -> Result<Reply<'m, R>, Error> {
        let (len, arrived) = loop {
            if let Some(kept) = self.take_kept(question, words) {
                break kept?;
            }
            let received = self.channel.receive();
            let is_it = |message: &Message| message.id == u64::from(question);
            if received.as_ref().map_or(true, is_it) {
                // Closed, if it was one started before: nobody waits for it again,
                // whether this is its answer or there is none in time.
                for open in &mut self.open {
                    open.take_if(|open| open.question == question);
                }
            }

            let message = received?;
            if is_it(&message) {
                let len = copy(&message, words)?;
                break (
                    len,
                    Arrived::moved(message.capabilities, self.server.window),
                );
            }
            keep(&mut self.open, &mut self.stash, message);
        };
        Reply::read(&words[..len], question, arrived)
    }

    /// The answer to `question` from the stash, if it is there, which closes
    /// the call.
    fn take_kept(
        &mut self,
        question: u32,
        words: &mut [u64],
    ) -> Option<Result<(usize, Arrived), Error>> {
        let i = find(&self.open, u64::from(question), true)?;
        let answer = self.open[i].take()?.answer?;

        let (part, _) = self.stash.part(i);
        let taken = answer.and_then(|(len, received)| {
            let arrived = Arrived::moved(received, self.server.window);
            let to = words.get_mut(..len).ok_or(Error::TooLong)?;
            to.copy_from_slice(&part[..len]);
            Ok((len, arrived))
        });
        Some(taken)
    }
}

/// The open call with this question, if it has been answered or not, as asked.
fn find(open: &[Option<Open>; OPEN_CALLS], question: u64, answered: bool) -> Option<usize> {
    let mut calls = open.iter().map(Option::as_ref);
    calls.position(|open| {
        let is_it =
            |open: &Open| u64::from(open.question) == question && open.answer.is_some() == answered;
        open.is_some_and(is_it)
    })
}

/// Keep an answer nobody waits for yet. One to a question that isn't open is
/// dropped: its caller gave up, or the server made it up.
fn keep(open: &mut [Option<Open>; OPEN_CALLS], stash: &mut Stash, message: Message) {
    let Some(i) = find(open, message.id, false) else {
        return;
    };
    let (words, window) = stash.part(i);
    let answer = copy(&message, words).map(|len| {
        let received = message.capabilities;
        (
            len,
            received.moved(window.space, window.first, window.count),
        )
    });
    if let Some(open) = &mut open[i] {
        open.answer = Some(answer);
    }
}

/// Copy a message's words into `words`: how many.
fn copy(message: &Message, words: &mut [u64]) -> Result<usize, Error> {
    let body = as_words(message.body.ok_or(Error::TooLong)?);
    let to = words.get_mut(..body.len()).ok_or(Error::TooLong)?;
    to.copy_from_slice(body);
    Ok(body.len())
}

impl Connection<'_> {
    /// `Caller::call` on object `target`.
    fn call_on<'m, P: Owned, R: Owned>(
        &mut self,
        target: u32,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        let question = self.number();
        let mut gives = Gives::new();
        let len = message::write_call::<P>(words, &mut gives, question, target, method, build);
        let gives = gives.as_slice();
        if self.server.capability == 0 || self.channel.deadline().is_some() {
            self.send(question, &words[..len], gives)?;
            return self.answer(question, words);
        }

        // In the CALL itself, unless capabilities go along: the kernel would
        // move them even if the server doesn't take the call.
        if len <= MAX_MESSAGE_LENGTH && gives.is_empty() {
            let reply = direct::ask(&self.server, label::MESSAGE, words, len, &[])?;
            match reply.label {
                label::MESSAGE => return Reply::read(&words[..reply.len], question, reply.arrived),
                label::IN_RING => return self.answer(question, words),
                label::BUSY => {}
                label::NO_CHANNEL => return Err(Error::Closed),
                error => return Err(Error::Kernel(sap_sys::sys::Error(error))),
            }
        }

        self.send(question, &words[..len], gives)?;
        let reply = direct::ask(&self.server, label::IN_RING, words, 0, &[])?;
        match reply.label {
            label::IN_RING => self.answer(question, words),
            // The server is another process than the one that had the channel.
            label::NO_CHANNEL => Err(Error::Closed),
            error => Err(Error::Kernel(sap_sys::sys::Error(error))),
        }
    }
}

impl Connection<'_> {
    /// `Start::start` on object `target`.
    fn start_on<P: Owned, R: Owned>(
        &mut self,
        target: u32,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        let free = self.open.iter().position(Option::is_none);
        let free = free.ok_or(Error::TooManyOpen)?;
        let number = self.number();
        let mut gives = Gives::new();
        let len = message::write_call::<P>(words, &mut gives, number, target, method, build);

        // Open before it is sent: its answer may arrive while the end of it
        // still waits for room.
        self.open[free] = Some(Open {
            question: number,
            answer: None,
        });
        if let Err(error) = self.send(number, &words[..len], gives.as_slice()) {
            self.open[free] = None;
            return Err(error);
        }
        Ok(Question {
            number,
            results: PhantomData,
        })
    }
}

/// The object that the channel was made for, if it was made for one. On a
/// channel that a client opened, only the connection itself answers here.
impl Caller for Connection<'_> {
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        self.call_on::<P, R>(TARGET, method, words, build)
    }
}

impl Start for Connection<'_> {
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        self.start_on::<P, R>(TARGET, method, words, build)
    }
}

/// An object of a connection's (`Connection::object`).
pub struct OnConnection<'c, 'b> {
    pub connection: &'c mut Connection<'b>,
    target: u32,
}

impl Caller for OnConnection<'_, '_> {
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        self.connection
            .call_on::<P, R>(self.target, method, words, build)
    }
}

impl Start for OnConnection<'_, '_> {
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        self.connection
            .start_on::<P, R>(self.target, method, words, build)
    }
}

impl Drop for Connection<'_> {
    /// Delete the capabilities of answers nobody waited for.
    fn drop(&mut self) {
        for open in self.open.iter().flatten() {
            if let Some(Ok((_, received))) = open.answer {
                drop(Arrived::kept(received, self.stash.window.space));
            }
        }
    }
}
