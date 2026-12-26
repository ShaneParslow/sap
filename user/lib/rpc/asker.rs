//! Calls over a channel by a program that also waits for other things, as a server does that
//! needs another one for its answers: an `Asker` never waits. Calls are started, and answers
//! are taken as they come, in whatever order that is; which question each answers says
//! `Arrival::answers`.
//!
//! Its end of the channel signals the notification that the program's thread waits on with
//! everything else (`sap_process::parent::OPEN_CHANNEL`). A server that listens
//! (`Listener`) tells the asker before it sleeps and after it woke, from `Serve::sleeps` and
//! `Serve::woke`.
//!
//! A program that has nothing else to wait for has it easier with a `Connection`.

use core::marker::PhantomData;

use capnp::traits::Owned;
use sap_channel::{Channel, Give};
use sap_message::{Method, as_bytes};

use crate::capabilities::Arrived;
use crate::connection::{Import, KIND, Question, RELEASE_WORDS};
use crate::connection_capnp::connection as methods;
use crate::direct::Object;
use crate::message::{self, Reply, as_words};
use crate::objects::{ADOPT, INTERFACE};
use crate::{Caller, Error, Gives, Start};

/// The caller's side of a channel to a server, for a thread that waits elsewhere.
pub struct Asker<'b> {
    channel: Channel<'b>,
    /// To call the server through the kernel, and where the capabilities in results
    /// arrive.
    server: Object,
    /// The signal that says that the server is gone.
    hang_up: u64,
    next_question: u32,
    /// The length in bytes of a call that there was no room for.
    wanted: Option<usize>,
}

impl<'b> Asker<'b> {
    /// One over `channel`, to the server that `server` calls on it. `hang_up` is the
    /// signal that says that the server is gone.
    pub fn new(channel: Channel<'b>, server: Object, hang_up: u64) -> Self {
        Asker {
            channel,
            server,
            hang_up,
            next_question: 1,
            wanted: None,
        }
    }

    /// The object that `capability` is to, a capability to this channel's server, to call on
    /// the channel. `words` is the memory for the messages.
    ///
    /// This does wait, for the server to answer, as a call through the kernel.
    pub fn adopt(&mut self, capability: Give, words: &mut [u64]) -> Result<Import, Error> {
        let method = Method {
            interface: INTERFACE,
            ordinal: ADOPT,
        };
        let reply = self
            .server
            .call::<methods::adopt_params::Owned, methods::adopt_results::Owned>(
                method,
                words,
                |params, gives| gives.set(params.into_reader(), 0, capability),
            )?;
        let object = reply.capabilities().import(reply.get()?, 0);
        object.ok_or(Error::Malformed)
    }

    /// The object `.0`, to start calls on. One fails with `Error::NoRoom` if the server has
    /// too much to read yet; the thread is woken once there is room for it.
    pub fn object<'a>(&'a mut self, object: &Import) -> OnAsker<'a, 'b> {
        OnAsker {
            asker: self,
            target: object.0,
        }
    }

    /// Say that `object` isn't used any more: whether there was room for that. If not, the
    /// thread is woken once there is, to say it again.
    pub fn release(&mut self, object: &Import) -> Result<bool, Error> {
        let mut words = [0; RELEASE_WORDS];
        let length = message::write_release(&mut words, object.0);
        let body = as_bytes(&words[..length]);
        if !self.channel.has_room(body.len()) {
            self.wanted = Some(body.len());
            return Ok(false);
        }
        self.channel.send_with(KIND, 0, body, &[])?;
        Ok(true)
    }

    /// The next answer that has arrived, in `words`, or none. An error means that the
    /// channel is of no more use: the server is gone, or broke its rules.
    pub fn next<'m>(&mut self, words: &'m mut [u64]) -> Result<Option<Arrival<'m>>, Error> {
        let Some(message) = self.channel.try_receive()? else {
            return match self.channel.is_hung_up() {
                true => Err(Error::Closed),
                false => Ok(None),
            };
        };
        let body = as_words(message.body.ok_or(Error::TooLong)?);
        let to = words.get_mut(..body.len()).ok_or(Error::TooLong)?;
        to.copy_from_slice(body);
        Ok(Some(Arrival {
            question: message.id,
            words: to,
            arrived: Arrived::moved(message.capabilities, self.server.window),
        }))
    }

    /// End the channel: the buffer it received into, for another one. No call on it is answered
    /// any more.
    pub fn into_buffer(self) -> &'b mut [u64] {
        self.channel.into_buffer()
    }

    /// The thread is about to sleep: whether there is nothing to do here before that,
    /// neither an answer to take nor a call to make again that there was no room for.
    pub fn sleeps(&mut self) -> bool {
        self.channel.prepare_to_receive(self.wanted)
    }

    /// The thread is awake, because of `signals` if any.
    pub fn woke(&mut self, signals: u64) {
        self.channel.woke();
        if signals & self.hang_up != 0 {
            self.channel.hang_up();
        }
    }
}

/// An answer, to one of the calls that were started.
pub struct Arrival<'m> {
    question: u64,
    words: &'m [u64],
    arrived: Arrived,
}

impl<'m> Arrival<'m> {
    /// Whether it is the one to `question`.
    pub fn answers<R>(&self, question: &Question<R>) -> bool {
        self.question == u64::from(question.number)
    }

    /// The results of `question`, whose answer it is.
    pub fn results<R: Owned>(self, question: Question<R>) -> Result<Reply<'m, R>, Error> {
        Reply::read(self.words, question.number, self.arrived)
    }
}

/// An object of an asker's server (`Asker::object`).
pub struct OnAsker<'a, 'b> {
    asker: &'a mut Asker<'b>,
    target: u32,
}

impl Start for OnAsker<'_, '_> {
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        let Asker {
            channel,
            next_question,
            wanted,
            ..
        } = &mut *self.asker;
        let number = *next_question;
        let mut gives = Gives::new();
        let length =
            message::write_call::<P>(words, &mut gives, number, self.target, method, build);

        let body = as_bytes(&words[..length]);
        if !channel.has_room(body.len()) {
            *wanted = Some(body.len());
            return Err(Error::NoRoom);
        }
        *wanted = None;
        channel.send_with(KIND, number.into(), body, gives.as_slice())?;

        // 0 is for calls that aren't a connection's.
        *next_question = number.checked_add(1).unwrap_or(1);
        Ok(Question {
            number,
            results: PhantomData,
        })
    }
}
