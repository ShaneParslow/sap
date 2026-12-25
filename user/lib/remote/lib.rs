//! A connection between sap and a program on another machine that uses standard Cap'n
//! Proto RPC (`interfaces/system/rpc.capnp`), over anything that carries bytes both ways
//! in order. The program at the other end needs no sap: any implementation of Cap'n
//! Proto RPC with two parties will do.
//!
//! This is the protocol alone, and nothing in it waits. Whoever has the bytes
//! (`user/programs/bridge`) gives them to `Connection::receive`, sends what
//! `Connection::take_output` returns, and does what `Connection::next_event` says:
//!
//! - the other machine calls an object of this one's (`Event::Called`): do that, in
//!   whatever time it takes, and give the results to `Connection::answer`;
//! - a call that this end made (`Connection::call`) has its results (`Event::Answered`).
//!
//! An object of the other machine's is an `Import`. In here:
//!
//! - `stream` finds the messages in the bytes, and lays them out as bytes;
//! - `payload` copies params and results out of messages and into them;
//! - `tables` has what each end remembers of the other: objects, calls and answers;
//! - `answering` does the calls of the other machine, and `asking` those of this one;
//! - this file has what a connection is, and takes the messages apart.
//!
//! The other machine isn't trusted. It reaches only the objects it was given: the one
//! it begins with (`Connection::new`), and those in calls and results. What it makes this
//! end remember comes from this end's memory, so a program that has several connections
//! keeps them apart.
//!
//! No part of this needs sap: its tests run on the host
//! (`cargo test -p sap-remote --target x86_64-unknown-linux-gnu`).
//!
//! TODO: results that the other machine wants sent elsewhere (`sendResultsTo`), which it
//! asks for when a method of its own ends in a call back here.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod answering;
mod asking;
mod payload;
mod stream;
mod tables;
#[cfg(test)]
mod tests;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use capnp::message::{Reader, SegmentArray};
use sap_message::rpc_capnp::{call, disembargo, message};
use sap_message::value;
use sap_message::{Exception, Method, as_bytes, reader_options};

use payload::SMALL;
use stream::{Input, Message};
use tables::{Answers, Exports, Imports, Questions};

/// A struct of a type this doesn't know, the params or results of a call: a copy as
/// `sap_message::value` makes it, with the capabilities in it, each with the word it goes
/// in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value<Object> {
    pub words: Vec<u64>,
    pub capabilities: Vec<(usize, Capability<Object>)>,
}

/// What a capability in a value is to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability<Object> {
    /// An object of this machine's. It is dropped when the other has no more use for it.
    Ours(Object),
    /// One of the other machine's. In a value from an event, each is a use of it that has
    /// to be given back (`Connection::release`).
    Theirs(Import),
}

/// An object of the other machine's, by its number there. It is there until this end has
/// given back all uses of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Import(u32);

/// A call of the other machine's, to be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallId(u32);

/// A call of this end's, or its asking for an object to begin with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Question(u32);

/// What this end calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Import(Import),
    /// The object that a question which isn't answered yet asks for
    /// (`Connection::ask_first`).
    Asked(Question),
}

/// Something for this end to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Event<Object> {
    /// Call `method` of `object`, and give the results to `Connection::answer`. The calls
    /// on one object are to be made in the order of their events.
    Called {
        id: CallId,
        object: Object,
        method: Method,
        params: Value<Object>,
    },
    /// The results of a question.
    Answered {
        question: Question,
        result: Result<Value<Object>, Exception>,
    },
}

/// Why a connection is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The other machine said so.
    Ended,
    /// What it sent isn't the protocol.
    Malformed(&'static str),
    /// A message longer than this end takes.
    TooLong,
    /// This end has no memory for what it sent.
    OutOfMemory,
}

impl From<capnp::Error> for Error {
    fn from(_: capnp::Error) -> Self {
        Error::Malformed("a malformed message")
    }
}

impl From<capnp::NotInSchema> for Error {
    fn from(_: capnp::NotInSchema) -> Self {
        Error::Malformed("a malformed message")
    }
}

/// Why something in a message can't be had.
enum Stop {
    /// Its call fails.
    Refused(Exception),
    /// It is in the answer to this call of the other machine's, which there isn't yet.
    Later(u32),
    /// The connection is over.
    Over(Error),
}

impl From<value::Error> for Stop {
    fn from(error: value::Error) -> Self {
        Stop::Refused(error.into())
    }
}

impl From<Exception> for Stop {
    fn from(exception: Exception) -> Self {
        Stop::Refused(exception)
    }
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Stop::Over(error)
    }
}

impl From<capnp::Error> for Stop {
    fn from(error: capnp::Error) -> Self {
        Stop::Over(error.into())
    }
}

impl From<capnp::NotInSchema> for Stop {
    fn from(error: capnp::NotInSchema) -> Self {
        Stop::Over(error.into())
    }
}

/// A message that waits for the answer to a call of the other machine's.
struct Waiting {
    answer: u32,
    message: Message,
}

/// This end of a connection.
pub struct Connection<Object> {
    /// What the other machine gets when it asks for something to begin with.
    first: Object,
    /// This machine's objects that the other has, and the other's that this one has.
    exports: Exports<Object>,
    imports: Imports,
    /// The other machine's calls, and this one's.
    answers: Answers<Object>,
    questions: Questions,
    waiting: Vec<Waiting>,
    /// The calls that were answered since `settle` last looked.
    answered: VecDeque<u32>,
    events: VecDeque<Event<Object>>,
    /// Why the connection is over, if that turned out between two calls of `receive`.
    broken: Option<Error>,
    input: Input,
    output: Vec<u8>,
}

/// The message that tells another machine why there is no connection with it: all that is
/// sent then, whatever it says.
pub fn refusal(reason: &str) -> Vec<u8> {
    let size = SMALL + reason.len() / size_of::<u64>() + 1;
    let words = payload::write(size, |message| {
        Exception::failed(reason).write(message.init_abort());
    });
    let mut output = Vec::new();
    stream::append(&mut output, &words);
    output
}

impl<Object: Clone> Connection<Object> {
    /// A new one, whose other end begins with `first`. It takes messages of up to
    /// `longest` words.
    pub fn new(first: Object, longest: usize) -> Self {
        Connection {
            first,
            exports: Exports::new(),
            imports: Imports::default(),
            answers: Answers::new(),
            questions: Questions::default(),
            waiting: Vec::new(),
            answered: VecDeque::new(),
            events: VecDeque::new(),
            broken: None,
            input: Input::new(longest),
            output: Vec::new(),
        }
    }

    /// Take `bytes`, the next from the other machine, and do what the messages say that
    /// are complete with them. There may be events and something to send afterwards. If it
    /// fails, the connection is over, and what there is to send says why.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let result = self.take(bytes);
        let reason = match result {
            Ok(()) | Err(Error::Ended) => return result,
            Err(Error::Malformed(reason)) => reason,
            Err(Error::TooLong) => "a message longer than sap takes",
            Err(Error::OutOfMemory) => "sap is out of memory",
        };
        self.output.extend(refusal(reason));
        result
    }

    /// What to send to the other machine next: everything since the last time.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.output)
    }

    /// The next thing to do, if there is something.
    pub fn next_event(&mut self) -> Option<Event<Object>> {
        self.events.pop_front()
    }

    fn take(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if let Some(error) = self.broken {
            return Err(error);
        }
        self.input.add(bytes)?;
        while let Some(message) = self.input.next()? {
            self.act(message)?;
            self.settle()?;
        }
        Ok(())
    }

    /// Do what `message` says, or keep it until the answer is there that it is about.
    fn act(&mut self, message: Message) -> Result<(), Error> {
        let segments = message.segments();
        let bytes: Vec<&[u8]> = segments.iter().map(|words| as_bytes(words)).collect();
        let length = segments.iter().map(|words| words.len()).sum();
        let reader = Reader::new(SegmentArray::new(&bytes), reader_options(length));
        let received = reader.get_root::<message::Reader>()?;

        let done = match received.which() {
            Ok(message::Bootstrap(bootstrap)) => Ok(self.give_first(bootstrap?.get_question_id())?),
            Ok(message::Call(call)) => {
                let call = call?;
                let Ok(call::send_results_to::Caller(())) = call.get_send_results_to().which()
                else {
                    return self.refuse(received, length);
                };
                self.answers.begin(call.get_question_id())?;
                self.take_call(&segments, call)
            }
            Ok(message::Return(answer)) => self.take_return(&segments, answer?),
            Ok(message::Finish(finish)) => {
                let finish = finish?;
                let release = finish.get_release_result_caps();
                Ok(self.finish(finish.get_question_id(), release)?)
            }
            Ok(message::Release(release)) => {
                let release = release?;
                let count = release.get_reference_count();
                Ok(self.exports.release(release.get_id(), count)?)
            }
            Ok(message::Disembargo(disembargo)) => {
                let disembargo = disembargo?;
                match disembargo.get_context().which() {
                    Ok(disembargo::context::SenderLoopback(embargo)) => {
                        self.echo(embargo, disembargo.get_target()?)
                    }
                    _ => return self.refuse(received, length),
                }
            }
            Ok(message::Abort(_)) => return Err(Error::Ended),
            Ok(message::Unimplemented(sent)) => Ok(self.not_understood(sent?)?),
            // What is about a third machine, a promise that this end asks the other about
            // anyway each time it uses it (`Resolve`), or from a later version.
            _ => return self.refuse(received, length),
        };
        self.keep_if_later(done, message)
    }

    /// Keep `message`, if that is why it couldn't be done.
    fn keep_if_later(&mut self, done: Result<(), Stop>, message: Message) -> Result<(), Error> {
        match done {
            Ok(()) => Ok(()),
            Err(Stop::Later(answer)) => {
                self.waiting.push(Waiting { answer, message });
                Ok(())
            }
            Err(Stop::Over(error)) => Err(error),
            Err(Stop::Refused(_)) => Err(Error::Malformed("a message about nothing")),
        }
    }

    /// Do what waited for the calls that were answered since the last time, which may
    /// answer more of them.
    fn settle(&mut self) -> Result<(), Error> {
        while let Some(answer) = self.answered.pop_front() {
            let waiting = core::mem::take(&mut self.waiting);
            for waiting in waiting {
                if waiting.answer == answer {
                    self.act_again(waiting.message)?;
                } else {
                    self.waiting.push(waiting);
                }
            }
            self.forget_if_finished(answer)?;
        }
        Ok(())
    }

    /// Do what `message` says, a call or an answer that waited.
    fn act_again(&mut self, message: Message) -> Result<(), Error> {
        let segments = message.segments();
        let bytes: Vec<&[u8]> = segments.iter().map(|words| as_bytes(words)).collect();
        let length = segments.iter().map(|words| words.len()).sum();
        let reader = Reader::new(SegmentArray::new(&bytes), reader_options(length));

        let done = match reader.get_root::<message::Reader>()?.which() {
            Ok(message::Call(call)) => self.take_call(&segments, call?),
            Ok(message::Return(answer)) => self.take_return(&segments, answer?),
            _ => unreachable!("only these wait"),
        };
        self.keep_if_later(done, message)
    }

    /// Say that `received`, a message of `length` words, is of a kind this end doesn't
    /// know, by sending it back.
    fn refuse(&mut self, received: message::Reader, length: usize) -> Result<(), Error> {
        let mut copied = Ok(());
        // What the message's pointers lead to more than once is copied as often.
        let size = received.total_size()?.word_count as usize;
        if size > length {
            return Err(Error::Malformed("a message that overlaps itself"));
        }
        self.send(SMALL + size, |mut message| {
            copied = message.set_unimplemented(received);
        });
        Ok(copied?)
    }
}
