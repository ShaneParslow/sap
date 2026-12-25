//! Writing and reading the messages of a call: the `Call`, and the `Return`
//! that answers it (`interfaces/system/rpc.capnp`). A message is one segment,
//! without a segment table, in memory given by whoever writes it.

use core::marker::PhantomData;

use capnp::ErrorKind;
use capnp::any_pointer;
use capnp::message::{Builder, Reader, ReaderSegments};
use capnp::traits::{IntoInternalStructReader, Owned};
use sap_channel::{Give, MAX_CAPABILITIES, Received};
use sap_message::rpc_capnp::{call, message, message_target, payload, return_};
use sap_message::value::{self, Place};
use sap_message::{Exception, Method, Segment, as_bytes, reader_options};
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::endpoint;

use crate::Error;
use crate::capabilities::{Arrived, Capabilities, Field, Gives, Host, word_of};
use crate::direct::label;
use crate::objects::Hosting;
use crate::waiting::Waiting;

/// Words a call takes besides its params.
pub const CALL_WORDS: usize = 13;
/// Words a return takes besides its results.
pub const RETURN_WORDS: usize = 8;
/// Words each capability takes besides its field, and one more for the first.
pub const CAPABILITY_WORDS: usize = 2;

/// Which pointer field of a `Payload` its content is.
const CONTENT: usize = 0;

/// Write a message into `words` with `write`: its length in words. The
/// capabilities to send with it are in `gives` afterwards. An answer has its
/// server's `hosting`.
fn write(
    words: &mut [u64],
    gives: &mut Gives,
    hosting: Option<Hosting>,
    write: impl FnOnce(message::Builder<'_>, &mut Gives) -> Result<(), Exception>,
) -> Result<usize, Exception> {
    gives.begin(words.as_ptr().addr(), hosting);
    let mut builder = Builder::new(Segment::new(&mut *words));
    write(builder.init_root(), gives)?;
    let len = builder.get_segments_for_output()[0].len() / size_of::<u64>();
    drop(builder);

    gives.write_fields(words);
    Ok(len)
}

/// Write the params or results `build` writes, and their capabilities.
fn write_payload<T: Owned>(
    mut payload: payload::Builder<'_>,
    gives: &mut Gives,
    build: impl FnOnce(T::Builder<'_>, &mut Gives) -> Result<(), Exception>,
) -> Result<(), Exception> {
    gives.begin_content(payload.reborrow_as_reader(), CONTENT);
    let content = payload.reborrow().init_content();
    build(content.init_as::<T::Builder<'_>>(), gives)?;
    gives.describe(&mut payload)
}

/// Write a call into `words`: its length. The capabilities to send with it are
/// in `gives` afterwards.
pub(crate) fn write_call<P: Owned>(
    words: &mut [u64],
    gives: &mut Gives,
    question: u32,
    target: u32,
    method: Method,
    build: impl FnOnce(P::Builder<'_>, &mut Gives),
) -> usize {
    let written = write(words, gives, None, |message, gives| {
        let mut call = message.init_call();
        call.set_question_id(question);
        call.reborrow().init_target().set_imported_cap(target);
        call.set_interface_id(method.interface);
        call.set_method_id(method.ordinal);
        call.set_no_promise_pipelining(true);
        write_payload::<P>(call.init_params(), gives, |params, gives| {
            build(params, gives);
            Ok(())
        })
    });
    match written {
        Ok(len) => len,
        Err(_) => unreachable!("nothing above fails"),
    }
}

/// Write into `words` that number `number` of the connection isn't used any
/// more: the message's length.
pub(crate) fn write_release(words: &mut [u64], number: u32) -> usize {
    let written = write(words, &mut Gives::new(), None, |message, _| {
        let mut release = message.init_release();
        release.set_id(number);
        release.set_reference_count(1);
        Ok(())
    });
    match written {
        Ok(len) => len,
        Err(_) => unreachable!("nothing above fails"),
    }
}

/// The number that the message in `words` releases, if it is a `Release`.
pub(crate) fn released(words: &[u64]) -> Option<u32> {
    let reader = Reader::new(Words(words), reader_options(words.len()));
    match reader.get_root::<message::Reader>().ok()?.which().ok()? {
        message::Release(release) => Some(release.ok()?.get_id()),
        _ => None,
    }
}

/// The words of a message a channel delivered, which start on a word
/// boundary; none if they aren't whole.
pub(crate) fn as_words(body: &[u8]) -> &[u64] {
    // SAFETY: any bits are a valid `u64`.
    match unsafe { body.align_to::<u64>() } {
        ([], words, []) => words,
        _ => &[],
    }
}

/// The words of a received message.
struct Words<'m>(&'m [u64]);

impl ReaderSegments for Words<'_> {
    fn get_segment(&self, index: u32) -> Option<&[u8]> {
        (index == 0).then(|| as_bytes(self.0))
    }
}

/// A call received, to be served.
pub struct Request<'m> {
    /// Which object the call is on, and for which client, by the badge the
    /// server gave the capability to it.
    pub badge: u64,
    pub method: Method,
    /// How many words its results may take, with `CAPABILITY_WORDS` more per
    /// capability: a call by the kernel can't be answered at the length that one
    /// on a channel can.
    pub room: usize,
    /// Which object of the connection it is on, by number.
    pub(crate) target: u32,
    /// The server's, once it is known what the call is on.
    pub(crate) host: Option<Host<'m>>,
    /// The reply object that the kernel answers it with, if it came that way.
    pub(crate) reply: Option<usize>,
    /// The badge of its client's channel, if it has one.
    pub(crate) channel: Option<u64>,
    question: u32,
    words: &'m [u64],
    reader: Reader<Words<'m>>,
    received: Received,
}

impl<'m> Request<'m> {
    /// The call in `words`, with the capabilities `received` with it. None if
    /// it isn't one.
    pub(crate) fn read(words: &'m [u64], received: Received) -> Option<Self> {
        let reader = Reader::new(Words(words), reader_options(words.len()));
        let call = call_in(&reader).ok()?;
        let Ok(message_target::ImportedCap(target)) = call.get_target().ok()?.which() else {
            return None;
        };

        let method = Method {
            interface: call.get_interface_id(),
            ordinal: call.get_method_id(),
        };
        Some(Request {
            badge: 0,
            method,
            room: 0,
            target,
            host: None,
            reply: None,
            channel: None,
            question: call.get_question_id(),
            words,
            reader,
            received,
        })
    }

    /// How many words the call's message has.
    pub fn length(&self) -> usize {
        self.words.len()
    }

    /// The badge of its client's channel, if it has one. No other client ever has that one,
    /// so a server can keep by it what goes with the client (`Serve::client_ended`).
    pub fn client(&self) -> Option<u64> {
        self.channel
    }

    /// What answers the call later, when its listener asks for answers
    /// (`crate::waiting`). The server then ends this one with `Answer::postponed`.
    pub fn wait(&self) -> Waiting {
        Waiting {
            reply: self.reply,
            channel: self.channel,
            question: self.question,
        }
    }

    /// The same for a call by the kernel, which can be answered at any time. None for one
    /// on a channel.
    pub fn postpone(&self) -> Option<Postponed> {
        Some(Postponed {
            reply: self.reply?,
            question: self.question,
        })
    }

    /// The question the answer is to.
    pub(crate) fn question(&self) -> u32 {
        self.question
    }

    /// The call's params.
    pub fn params<P: Owned>(&self) -> Result<P::Reader<'_>, Exception> {
        let params = call_in(&self.reader)?.get_params()?;
        Ok(params.get_content().get_as()?)
    }

    /// The capabilities in its params.
    pub fn capabilities(&self) -> Capabilities<'_> {
        let params = call_in(&self.reader).and_then(|call| call.get_params());
        Capabilities::new(params.ok(), self.received, self.host)
    }

    /// Copy the value in pointer field `field` of `of`, a struct of the params,
    /// into `out`, whatever its type (`sap_message::value`): how many words it takes. It has
    /// to be a struct. For each capability in it, `capability` gets what the field
    /// has, and the word of the value it goes in.
    pub fn opaque<'a>(
        &self,
        of: impl IntoInternalStructReader<'a>,
        field: usize,
        out: &mut [u64],
        mut capability: impl FnMut(Option<Field<'_>>, usize) -> Result<(), Exception>,
    ) -> Result<usize, Exception> {
        let field = word_of(self.words.as_ptr().addr(), of, field)
            .ok_or_else(|| Exception::failed("a value left out"))?;
        let capabilities = self.capabilities();
        let place = Place {
            segment: 0,
            word: field,
        };
        value::copy(&[self.words], place, out, |index, word| {
            capability(capabilities.at(index), word)
        })
    }

    /// The same for all of its params, for a server that passes the call on.
    pub fn opaque_params(
        &self,
        out: &mut [u64],
        capability: impl FnMut(Option<Field<'_>>, usize) -> Result<(), Exception>,
    ) -> Result<usize, Exception> {
        let params = call_in(&self.reader)?.get_params()?;
        self.opaque(params, CONTENT, out, capability)
    }
}

/// The call in a message.
fn call_in<'a>(reader: &'a Reader<Words<'_>>) -> Result<call::Reader<'a>, capnp::Error> {
    match reader.get_root::<message::Reader>()?.which()? {
        message::Call(call) => call,
        _ => Err(capnp::Error::from_kind(ErrorKind::Failed)),
    }
}

/// Where the answer to a call goes.
pub struct Answer<'m> {
    words: &'m mut [u64],
    gives: &'m mut Gives,
    question: u32,
    hosting: Hosting,
}

/// An answer, written: where its `Answer` said, with the capabilities to send.
#[derive(Clone, Copy)]
pub struct Answered {
    /// Its length in words.
    pub(crate) len: usize,
    pub(crate) question: u32,
    /// There is none yet (`Postponed`).
    pub(crate) is_postponed: bool,
}

impl Answered {
    fn new(len: usize, question: u32) -> Self {
        Answered {
            len,
            question,
            is_postponed: false,
        }
    }
}

/// A call by the kernel to be answered later, whose caller waits.
pub struct Postponed {
    reply: usize,
    question: u32,
}

impl Postponed {
    /// Answer it with the results `build` writes, without capabilities, or the
    /// exception it returns, in `words`. Returns the slot of the reply object it had,
    /// which can be used again.
    pub fn results<R: Owned>(
        self,
        words: &mut [u64],
        build: impl FnOnce(R::Builder<'_>) -> Result<(), Exception>,
    ) -> usize {
        self.answer(words, |answer| {
            answer.results::<R>(|results, _| build(results))
        })
    }

    /// Answer it with the value `results`, words as `Reply::opaque` gives them, and
    /// `capabilities`, each with the word it goes in; otherwise as `results`. A value too
    /// long for the kernel's messages becomes an exception.
    pub fn opaque(
        self,
        words: &mut [u64],
        results: &[u64],
        capabilities: &[(usize, Give)],
    ) -> usize {
        let count = capabilities.len();
        let length = RETURN_WORDS + results.len() + 1 + count * CAPABILITY_WORDS;
        if length > MAX_MESSAGE_LENGTH || count > MAX_CAPABILITIES {
            let reason = "results longer than the kernel's messages";
            return self.exception(words, &Exception::failed(reason));
        }
        self.answer(words, |answer| {
            answer.results::<any_pointer::Owned>(|content, gives| {
                let start = value::place(content, results);
                gives.set_opaque_content(start, capabilities.iter().copied());
                Ok(())
            })
        })
    }

    /// Answer it that the call failed; otherwise as `results`.
    pub fn exception(self, words: &mut [u64], exception: &Exception) -> usize {
        self.answer(words, |answer| answer.exception(exception))
    }

    /// Answer it with what `write` writes, in `words`.
    fn answer(self, words: &mut [u64], write: impl FnOnce(Answer<'_>) -> Answered) -> usize {
        let mut gives = Gives::new();
        let hosting = Hosting::new(0, 0, 0, None);
        let answer = Answer::new(words, &mut gives, self.question, hosting);
        let answered = write(answer);

        // Nobody hears it if the caller is gone.
        let message = &words[..answered.len];
        let _ = endpoint::reply(self.reply, label::MESSAGE, message, gives.as_slice());
        self.reply
    }
}

impl<'m> Answer<'m> {
    /// An answer to `question`, to be written into `words`, and what it sends into
    /// `gives`.
    pub(crate) fn new(
        words: &'m mut [u64],
        gives: &'m mut Gives,
        question: u32,
        hosting: Hosting,
    ) -> Self {
        Answer {
            words,
            gives,
            question,
            hosting,
        }
    }

    /// Answer with the results `build` writes, or the exception it returns.
    /// Results that don't fit a message panic: `build` keeps them within what
    /// a message takes, whatever the caller asked for.
    /// TODO: an exception instead, once capnp-rust's builder can report it.
    pub fn results<R: Owned>(
        self,
        build: impl FnOnce(R::Builder<'_>, &mut Gives) -> Result<(), Exception>,
    ) -> Answered {
        let Answer {
            words,
            gives,
            question,
            hosting,
        } = self;
        let written = write(words, gives, Some(hosting), |message, gives| {
            let answer = begin(message, question);
            write_payload::<R>(answer.init_results(), gives, build)
        });
        match written {
            Ok(len) => Answered::new(len, question),
            Err(exception) => Answer::new(words, gives, question, hosting).exception(&exception),
        }
    }

    /// How many words the results may take, as `Request::room`.
    pub fn room(&self) -> usize {
        self.words.len() - RETURN_WORDS
    }

    /// There is no answer yet: the server gives it later (`Request::wait`,
    /// `Request::postpone`).
    pub fn postponed(self) -> Answered {
        Answered {
            is_postponed: true,
            ..Answered::new(0, self.question)
        }
    }

    /// Answer that the call failed.
    pub fn exception(self, exception: &Exception) -> Answered {
        let question = self.question;
        let written = write(self.words, self.gives, None, |message, _| {
            exception.write(begin(message, question).init_exception());
            Ok(())
        });
        match written {
            Ok(len) => Answered::new(len, question),
            Err(_) => unreachable!("nothing above fails"),
        }
    }
}

/// Begin the return that answers `question`.
fn begin(message: message::Builder<'_>, question: u32) -> return_::Builder<'_> {
    let mut answer = message.init_return();
    answer.set_answer_id(question);
    // Nothing of the call is kept once it is answered.
    answer.set_no_finish_needed(true);
    answer
}

/// The results of a call. The capabilities in them are deleted with it, so
/// whoever keeps one moves it out first.
pub struct Reply<'m, R> {
    words: &'m [u64],
    reader: Reader<Words<'m>>,
    arrived: Arrived,
    results: PhantomData<R>,
}

impl<'m, R: Owned> Reply<'m, R> {
    /// The reply to `question` in `words`, with the capabilities that
    /// `arrived` with it, or why there are no results.
    pub(crate) fn read(words: &'m [u64], question: u32, arrived: Arrived) -> Result<Self, Error> {
        let reader = Reader::new(Words(words), reader_options(words.len()));
        let answer = return_in(&reader).map_err(|_| Error::Malformed)?;
        if answer.get_answer_id() != question {
            return Err(Error::Malformed);
        }

        match answer.which() {
            Ok(return_::Results(Ok(_))) => {}
            Ok(return_::Exception(Ok(exception))) => {
                return Err(Error::Exception(Exception::read(exception)));
            }
            _ => return Err(Error::Malformed),
        }
        Ok(Reply {
            words,
            reader,
            arrived,
            results: PhantomData,
        })
    }

    /// The results themselves.
    pub fn get(&self) -> Result<R::Reader<'_>, Error> {
        let content = self.payload().map(|payload| payload.get_content());
        content
            .and_then(|content| content.get_as())
            .map_err(|_| Error::Malformed)
    }

    /// Copy them into `out`, whatever their type, as `Request::opaque` does a field.
    pub fn opaque(
        &self,
        out: &mut [u64],
        mut capability: impl FnMut(Option<Field<'_>>, usize) -> Result<(), Exception>,
    ) -> Result<usize, Exception> {
        let field = word_of(self.words.as_ptr().addr(), self.payload()?, CONTENT)
            .ok_or_else(|| Exception::failed("a value left out"))?;
        let place = Place {
            segment: 0,
            word: field,
        };
        let capabilities = self.capabilities();
        value::copy(&[self.words], place, out, |index, word| {
            capability(capabilities.at(index), word)
        })
    }

    /// The capabilities in them.
    pub fn capabilities(&self) -> Capabilities<'_> {
        Capabilities::new(self.payload().ok(), self.arrived.received(), None)
    }

    fn payload(&self) -> Result<payload::Reader<'_>, capnp::Error> {
        match return_in(&self.reader)?.which()? {
            return_::Results(payload) => payload,
            _ => Err(capnp::Error::from_kind(ErrorKind::Failed)),
        }
    }
}

/// The return in a message.
fn return_in<'a>(reader: &'a Reader<Words<'_>>) -> Result<return_::Reader<'a>, capnp::Error> {
    match reader.get_root::<message::Reader>()?.which()? {
        message::Return(answer) => answer,
        _ => Err(capnp::Error::from_kind(ErrorKind::Failed)),
    }
}
