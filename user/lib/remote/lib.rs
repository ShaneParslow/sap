//! A connection between sap and a program on another machine that uses standard Cap'n
//! Proto RPC (`interfaces/system/rpc.capnp`), over anything that carries bytes both ways
//! in order. The program at the other end needs no sap: any implementation of Cap'n
//! Proto RPC with two parties will do.
//!
//! This is the protocol alone. Whoever has the bytes (`user/programs/bridge`) gives them
//! to `Connection::receive` and sends what `Connection::take_output` returns, and does
//! the calls that arrive (`Objects`). In here:
//!
//! - `stream` finds the messages in the bytes, and lays them out as bytes;
//! - `tables` has what the other machine may call, by the numbers it was given, and the
//!   answers it still has a use for;
//! - this file does what the messages say.
//!
//! The other machine isn't trusted. It reaches only the objects it was given: the one
//! it begins with (`Connection::new`), and those in the results of its calls. What it
//! makes this end remember comes from this end's memory, so a program that has several
//! connections keeps them apart.
//!
//! No part of this needs sap: its tests run on the host
//! (`cargo test -p sap-remote --target x86_64-unknown-linux-gnu`).
//!
//! TODO: objects of the other machine's: a capability to one can't be passed yet.
//! TODO: do several calls at once: one that takes long holds up those after it.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod stream;
mod tables;
#[cfg(test)]
mod tests;

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, Reader, SegmentArray};
use sap_message::rpc_capnp::{
    call, cap_descriptor, message, message_target, payload, promised_answer, return_,
};
use sap_message::value;
use sap_message::{Exception, Method, Segment, as_bytes, reader_options};

use stream::Input;
use tables::{Answer, Answers, Exports};

/// A struct of a type this doesn't know, the params or results of a call: a copy as
/// `sap_message::value` makes it, with the capabilities in it, each with the word it goes
/// in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value<Object> {
    pub words: Vec<u64>,
    pub capabilities: Vec<(usize, Object)>,
}

/// This machine's objects, which the other one calls.
pub trait Objects {
    /// One of them. It is dropped when the other machine has no more use for it.
    type Object: Clone;

    /// Call `method` of `object` and wait for the results.
    fn call(
        &mut self,
        object: &Self::Object,
        method: Method,
        params: &Value<Self::Object>,
    ) -> Result<Value<Self::Object>, Exception>;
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

/// This end of a connection.
pub struct Connection<O: Objects> {
    objects: O,
    /// What the other machine gets when it asks for something to begin with.
    first: O::Object,
    exports: Exports<O::Object>,
    answers: Answers<O::Object>,
    input: Input,
    output: Vec<u8>,
}

impl<O: Objects> Connection<O> {
    /// A new one, whose other end begins with `first`, one of `objects`. It takes
    /// messages of up to `longest` words.
    pub fn new(objects: O, first: O::Object, longest: usize) -> Self {
        Connection {
            objects,
            first,
            exports: Exports::new(),
            answers: Answers::new(),
            input: Input::new(longest),
            output: Vec::new(),
        }
    }

    /// Take `bytes`, the next from the other machine, and do what the messages say that
    /// are complete with them. There may be something to send afterwards, also when it
    /// fails: the connection is over then, and the other machine is told why.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let result = self.take(bytes);
        let reason = match result {
            Ok(()) | Err(Error::Ended) => return result,
            Err(Error::Malformed(reason)) => reason,
            Err(Error::TooLong) => "a message longer than sap takes",
            Err(Error::OutOfMemory) => "sap is out of memory",
        };
        self.send(SMALL, |message| {
            Exception::failed(reason).write(message.init_abort());
        });
        result
    }

    /// What to send to the other machine next: everything since the last time.
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.output)
    }

    /// The objects, as `new` got them.
    pub fn objects(&mut self) -> &mut O {
        &mut self.objects
    }

    fn take(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.input.add(bytes)?;
        while let Some(message) = self.input.next()? {
            self.act(&message.segments())?;
        }
        Ok(())
    }

    /// Do what the message with `segments` says.
    fn act(&mut self, segments: &[&[u64]]) -> Result<(), Error> {
        let bytes: Vec<&[u8]> = segments.iter().map(|words| as_bytes(words)).collect();
        let length = segments.iter().map(|words| words.len()).sum();
        let reader = Reader::new(SegmentArray::new(&bytes), reader_options(length));
        let received = reader.get_root::<message::Reader>()?;

        match received.which() {
            Ok(message::Bootstrap(bootstrap)) => {
                // The results are the capability itself.
                let first = Value {
                    words: vec![0],
                    capabilities: vec![(0, self.first.clone())],
                };
                self.answer(bootstrap?.get_question_id(), Ok(first))
            }
            Ok(message::Call(call)) => {
                let call = call?;
                let Ok(call::send_results_to::Caller(())) = call.get_send_results_to().which()
                else {
                    return self.refuse(received, length);
                };
                let result = match self.call(segments, call) {
                    Ok(results) => Ok(results),
                    Err(Stop::Refused(exception)) => Err(exception),
                    Err(Stop::Over(error)) => return Err(error),
                };
                self.answer(call.get_question_id(), result)
            }
            Ok(message::Finish(finish)) => {
                let finish = finish?;
                let answer = self.answers.remove(finish.get_question_id())?;
                if let (Answer::Results { exports, .. }, true) =
                    (answer, finish.get_release_result_caps())
                {
                    exports
                        .into_iter()
                        .try_for_each(|number| self.exports.release(number, 1))?;
                }
                Ok(())
            }
            Ok(message::Release(release)) => {
                let release = release?;
                let count = release.get_reference_count();
                self.exports.release(release.get_id(), count)
            }
            Ok(message::Abort(_)) => Err(Error::Ended),
            // Something this end sent, which the other can do without.
            Ok(message::Unimplemented(_)) => Ok(()),
            Ok(message::Return(_)) => Err(Error::Malformed("an answer to no question")),
            // What is about objects of the other machine's, or of a third one, or from a
            // later version.
            _ => self.refuse(received, length),
        }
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

    /// Make the call `call` of the message with `segments`: its results.
    fn call(&mut self, segments: &[&[u64]], call: call::Reader) -> Result<Value<O::Object>, Stop> {
        let object = match call.get_target()?.which()? {
            message_target::ImportedCap(number) => self.exports.get(number)?,
            message_target::PromisedAnswer(promised) => self.promised(promised?)?,
        };
        let params = self.params(segments, call.get_params()?)?;
        let method = Method {
            interface: call.get_interface_id(),
            ordinal: call.get_method_id(),
        };
        Ok(self.objects.call(&object, method, &params)?)
    }

    /// The object in the results of an earlier call, which the other machine may use
    /// before it has them.
    fn promised(&self, promised: promised_answer::Reader) -> Result<O::Object, Stop> {
        let results = match self.answers.get(promised.get_question_id())? {
            Answer::Results { value, .. } => value,
            Answer::Failed(exception) => return Err(Stop::Refused(*exception)),
        };

        let mut word = Some(0);
        for step in promised.get_transform()? {
            if let promised_answer::op::GetPointerField(field) = step.which()? {
                let field = usize::from(field);
                word = word.and_then(|at| value::field_of(&results.words, at, field));
            }
        }

        let mut capabilities = results.capabilities.iter();
        let found = capabilities.find(|(at, _)| Some(*at) == word);
        let object = found.map(|(_, object)| object.clone());
        let missing = || Exception::failed("the results have no such capability");
        Ok(object.ok_or_else(missing)?)
    }

    /// A copy of a call's params.
    fn params(
        &self,
        segments: &[&[u64]],
        params: payload::Reader,
    ) -> Result<Value<O::Object>, Stop> {
        let table = params.get_cap_table()?;
        let mut capabilities = Vec::new();
        let field = value::place_of(segments, params, CONTENT);
        let field = field.filter(|field| segments[field.segment][field.word] != 0);
        let Some(field) = field else {
            // Left out, which is the same as a struct with nothing in it.
            return Ok(Value {
                words: vec![value::EMPTY_STRUCT],
                capabilities,
            });
        };

        // As long as the message, unless it has something more than once.
        let mut words = vec![0; segments.iter().map(|words| words.len()).sum()];
        let length = value::copy(segments, field, &mut words, |index, word| {
            let descriptor = table.try_get(index).ok_or(value::Error::Malformed)?;
            if let Some(object) = self.described(descriptor)? {
                capabilities.push((word, object));
            }
            Ok::<_, Stop>(())
        })?;
        words.truncate(length);
        Ok(Value {
            words,
            capabilities,
        })
    }

    /// The object that a capability in params is to; none for one that is null.
    fn described(&self, descriptor: cap_descriptor::Reader) -> Result<Option<O::Object>, Stop> {
        match descriptor.which()? {
            cap_descriptor::None(()) => Ok(None),
            cap_descriptor::ReceiverHosted(number) => Ok(Some(self.exports.get(number)?)),
            cap_descriptor::ReceiverAnswer(promised) => Ok(Some(self.promised(promised?)?)),
            cap_descriptor::SenderHosted(_)
            | cap_descriptor::SenderPromise(_)
            | cap_descriptor::ThirdPartyHosted(_) => {
                let reason = "sap can't call objects of the other machine's yet";
                Err(Exception::failed(reason).into())
            }
        }
    }

    /// Answer `question` with `result`, and keep that until the other machine is done
    /// with it.
    fn answer(
        &mut self,
        question: u32,
        result: Result<Value<O::Object>, Exception>,
    ) -> Result<(), Error> {
        self.answers.check_new(question)?;
        let answer = match result {
            Ok(value) => {
                let exports = value.capabilities.iter();
                let exports = exports.map(|(_, object)| self.exports.add(object.clone()));
                let exports: Vec<u32> = exports.collect();
                self.send_results(question, &value, &exports);
                Answer::Results { value, exports }
            }
            Err(exception) => {
                self.send(SMALL, |message| {
                    exception.write(begin(message, question).init_exception());
                });
                Answer::Failed(exception)
            }
        };
        self.answers.add(question, answer);
        Ok(())
    }

    /// Send the results `value`, whose capabilities are to be called by the numbers
    /// `exports`.
    fn send_results(&mut self, question: u32, value: &Value<O::Object>, exports: &[u32]) {
        let size = SMALL + value.words.len() + exports.len() * DESCRIPTOR;
        // The words of the message that its content is at, and is a pointer to.
        let (mut start, mut field) = (0, 0);
        let mut words = write(size, |message| {
            let mut results = begin(message, question).init_results();
            let mut table = results.reborrow().init_cap_table(exports.len() as u32);
            for (i, &number) in exports.iter().enumerate() {
                table.reborrow().get(i as u32).set_sender_hosted(number);
            }

            start = value::place(results.reborrow().init_content(), &value.words);
            let content = value::pointers(results.into_reader());
            field = content[CONTENT * size_of::<u64>()..].as_ptr().addr();
        });

        let first = words.as_ptr().addr();
        let start = (start - first) / size_of::<u64>();
        let field = (field - first) / size_of::<u64>();
        words[field] = value::moved_root(value.words[0], start, field);
        for (index, (word, _)) in value.capabilities.iter().enumerate() {
            // The results may be a capability themselves.
            let word = if *word == 0 { field } else { start + word };
            words[word] = value::capability(index as u32);
        }
        stream::append(&mut self.output, &words);
    }

    /// Send the message that `build` writes, which takes at most `size` words.
    fn send(&mut self, size: usize, build: impl FnOnce(message::Builder)) {
        let words = write(size, build);
        stream::append(&mut self.output, &words);
    }
}

/// Why there are no results of a call.
enum Stop {
    /// The call fails.
    Refused(Exception),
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

/// Which pointer field of a `Payload` its content is.
const CONTENT: usize = 0;

/// The words of any message this end sends, but for a value and its table of
/// capabilities; and of an entry there.
const SMALL: usize = 32;
const DESCRIPTOR: usize = 2;

/// The words of the message that `build` writes, which are at most `size`. They stay
/// where they were written.
fn write(size: usize, build: impl FnOnce(message::Builder)) -> Vec<u64> {
    let mut words = vec![0; size];
    let mut message = Builder::new(Segment::new(&mut words));
    build(message.init_root());
    let length = message.get_segments_for_output()[0].len() / size_of::<u64>();
    drop(message);

    words.truncate(length);
    words
}

/// Begin the answer to `question`. The capabilities in its params aren't kept.
fn begin(message: message::Builder, question: u32) -> return_::Builder {
    let mut answer = message.init_return();
    answer.set_answer_id(question);
    answer.set_release_param_caps(true);
    answer
}
