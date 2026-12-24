//! Writing and reading the messages of a call: the `Call`, and the `Return`
//! that answers it (`interfaces/system/rpc.capnp`). A message is one segment,
//! without a segment table, in memory given by whoever writes it.

use core::marker::PhantomData;
use core::ptr::NonNull;

use capnp::ErrorKind;
use capnp::message::{Allocator, Builder, Reader, ReaderOptions, ReaderSegments};
use capnp::traits::{IntoInternalStructReader, Owned};
use sap_channel::Received;
use sap_sys::endpoint;

use crate::capabilities::{Arrived, Capabilities, Field, Gives, Host, word_of};
use crate::direct::{as_kernel_words, label};
use crate::exception::Exception;
use crate::objects::Hosting;
use crate::opaque;
use crate::rpc_capnp::{call, message, message_target, payload, return_};
use crate::{Error, rpc_capnp};

/// Words a call takes besides its params.
pub const CALL_WORDS: usize = 13;
/// Words a return takes besides its results.
pub const RETURN_WORDS: usize = 8;
/// Words each capability takes besides its field, and one more for the first.
pub const CAPABILITY_WORDS: usize = 2;

/// How many times over a message may be read, at most.
const READS: usize = 64;

/// How to read a message of `words` words from someone who isn't trusted.
///
/// Pointers in a message may lead to the same place, so a short message can
/// describe a huge one: a list of lists, all the same list. What is read, or
/// measured to be copied, is counted, and no more than `READS` times the
/// message's own length is.
pub fn reader_options(words: usize) -> ReaderOptions {
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(Some(READS * words));
    options
}

/// A method of an interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Method {
    /// The interface's id in its schema.
    pub interface: u64,
    /// The method's ordinal.
    pub ordinal: u16,
}

/// The memory a message is written into, which it must fit: one segment.
struct Segment<'m> {
    words: &'m mut [u64],
}

// SAFETY: the one segment is the memory borrowed, whole words, zeroed, and
// given out once: a second request panics, as the first leaves nothing.
unsafe impl Allocator for Segment<'_> {
    fn allocate_segment(&mut self, minimum_size: u32) -> (NonNull<u8>, u32) {
        let words = core::mem::take(&mut self.words);
        assert!(
            minimum_size as usize <= words.len() && !words.is_empty(),
            "rpc: a message too long for its memory"
        );
        words.fill(0);
        (NonNull::from(&mut *words).cast(), words.len() as u32)
    }

    unsafe fn deallocate_segment(&mut self, _: NonNull<u8>, _: u32, _: u32) {
        // The message stays where it was written.
    }
}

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
    let mut builder = Builder::new(Segment { words: &mut *words });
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

/// A message's words as bytes, for a channel.
pub(crate) fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: any bytes are valid `u8`s, and the slice covers exactly the
    // words' memory, which it borrows.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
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
    pub badge: usize,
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

    /// What answers the call later. The server then ends this one with
    /// `Answer::postponed`. None if the caller didn't wait for its answer
    /// (`Start`), and the call has to be answered now.
    /// TODO: those too, once somebody starts a call that takes long.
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
    /// into `out`, whatever its type (`opaque`): how many words it takes. It has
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
        opaque::copy(self.words, field, out, |index, word| {
            capability(capabilities.at(index), word)
        })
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

/// A call to be answered later, whose caller waits.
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
        let mut gives = Gives::new();
        let hosting = Hosting::new(0, 0, 0, None);
        let answer = Answer::new(words, &mut gives, self.question, hosting);
        let answered = answer.results::<R>(|results, _| build(results));

        // Nobody hears it if the caller is gone.
        let message = &as_kernel_words(words)[..answered.len];
        let _ = endpoint::reply(self.reply, label::MESSAGE, message, &[]);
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

    /// There is no answer yet: the server gives it later (`Request::postpone`).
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

    /// The capabilities in them.
    pub fn capabilities(&self) -> Capabilities<'_> {
        Capabilities::new(self.payload().ok(), self.arrived.received(), None)
    }

    fn payload(&self) -> Result<rpc_capnp::payload::Reader<'_>, capnp::Error> {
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
