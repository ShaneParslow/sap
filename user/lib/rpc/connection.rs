//! Calls over a channel, the caller's side: messages of any length the
//! server's buffer holds, and up to `OPEN_CALLS` calls open at once.
//!
//! A call goes into the ring, and so does its answer, matched by the number
//! of its question. If the caller waits for the answer anyway, the kernel's
//! CALL is worth it: a short call goes in the CALL itself, and for a longer
//! one an empty CALL lets the server run on the caller's time. The server
//! takes what is in the ring before a call that came in a CALL, so calls are
//! served in the order they were made, whichever way each went.

use core::marker::PhantomData;

use capnp::traits::Owned;
use sap_channel::{Channel, Message, Received};
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;

use crate::capabilities::{Arrived, Window};
use crate::direct::{self, Object, TARGET, label};
use crate::message::{self, Method, Reply, as_bytes, as_words};
use crate::{Caller, Error, Gives, Start};

/// How many calls started and not waited for a connection holds.
pub const OPEN_CALLS: usize = 8;

/// The kind of a channel's messages that are RPC messages.
pub(crate) const KIND: u32 = 1;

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
    number: u32,
    results: PhantomData<R>,
}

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
    fn send(&mut self, question: u32, words: &[u64], gives: &Gives) -> Result<(), Error> {
        let Connection {
            channel,
            stash,
            open,
            ..
        } = self;
        let gives = gives.as_slice();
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
            let message = self.channel.receive()?;
            if message.id == u64::from(question) {
                // Closed, if it was one started before.
                for open in &mut self.open {
                    open.take_if(|open| open.question == question);
                }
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

impl Caller for Connection<'_> {
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        let question = self.number();
        let (len, gives) = message::write_call::<P>(words, question, TARGET, method, build);
        if self.server.capability == 0 {
            self.send(question, &words[..len], &gives)?;
            return self.answer(question, words);
        }

        // In the CALL itself, unless capabilities go along: the kernel would
        // move them even if the server doesn't take the call.
        let none = Gives::new(0);
        if len <= MAX_MESSAGE_LENGTH && gives.as_slice().is_empty() {
            let reply = direct::ask(&self.server, label::MESSAGE, words, len, &none)?;
            match reply.label {
                label::MESSAGE => return Reply::read(&words[..reply.len], question, reply.arrived),
                label::IN_RING => return self.answer(question, words),
                label::BUSY => {}
                error => return Err(Error::Kernel(sap_sys::sys::Error(error))),
            }
        }

        self.send(question, &words[..len], &gives)?;
        let reply = direct::ask(&self.server, label::IN_RING, words, 0, &none)?;
        match reply.label {
            label::IN_RING => self.answer(question, words),
            // The server is another process than the one that had the channel.
            label::NO_CHANNEL => Err(Error::Closed),
            error => Err(Error::Kernel(sap_sys::sys::Error(error))),
        }
    }
}

impl Start for Connection<'_> {
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        let free = self.open.iter().position(Option::is_none);
        let free = free.ok_or(Error::TooManyOpen)?;
        let number = self.number();
        let (len, gives) = message::write_call::<P>(words, number, TARGET, method, build);

        // Open before it is sent: its answer may arrive while the end of it
        // still waits for room.
        self.open[free] = Some(Open {
            question: number,
            answer: None,
        });
        if let Err(error) = self.send(number, &words[..len], &gives) {
            self.open[free] = None;
            return Err(error);
        }
        Ok(Question {
            number,
            results: PhantomData,
        })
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
