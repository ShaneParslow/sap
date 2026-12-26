//! Calls on objects of other processes, as Cap'n Proto RPC messages
//! (`interfaces/system/rpc.capnp`): the same message whichever way it
//! travels, on one machine or, later, between two.
//!
//! Programs don't use this crate's parts directly but what is generated from
//! a schema's interfaces (`sap_interfaces::rpc`): a client with a function
//! per method, and a trait to serve the interface with. Underneath:
//!
//! - `message` writes and reads the messages, a `Call` and its `Return`, in
//!   memory of the caller's. Nothing here allocates.
//! - `capabilities` is what a message's capability fields hold: the kernel
//!   moves the capabilities beside the message, and the message's table says
//!   which is which.
//! - Values of a type that the program doesn't know are copied from one message into
//!   another by `sap_message::value`.
//! - `direct` carries a call in the kernel's CALL and its answer in the
//!   REPLY, on a capability to the object: `Object` for the caller, `Listener`
//!   for the server.
//!
//! - `connection` carries calls in a channel's ring (`sap-channel`), with
//!   their answers, for messages of any length and several calls at once; a
//!   short one goes in the kernel's CALL all the same when the caller waits
//!   for it anyway.
//! - `asker` is the same for a program that waits for other things too, and never for an
//!   answer.
//! - `listener` is the server's side of both, and `objects` what each number is
//!   that a connection's client uses instead of a capability.
//! - `waiting` is calls that a server answers later.
//!
//! What differs from Cap'n Proto RPC between machines, all of it allowed by
//! the protocol: a kernel capability in a message is a descriptor of kind
//! `none` whose `attachedFd` is its place beside the message; a call by the
//! kernel is on `importedCap` 0, the object its capability is to, and its
//! REPLY answers question 0; and a connection starts without `Bootstrap`: the
//! client brings the capabilities it has (`Connection::adopt`).
//!
//! TODO: giving a call up; pipelining.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod asker;
mod capabilities;
mod connection;
mod direct;
mod few;
mod listener;
mod message;
mod objects;
mod waiting;

/// Generated from `interfaces/system/connection.capnp`.
#[allow(clippy::all, dead_code)]
mod connection_capnp {
    include!(concat!(env!("OUT_DIR"), "/connection_capnp.rs"));
}

pub use asker::{Arrival, Asker, OnAsker};
pub use capabilities::{Capabilities, Field, Gives, Sent, Window};
pub use connection::{Connection, Import, OPEN_CALLS, OnConnection, Question, Stash};
pub use direct::{Object, label};
pub use listener::{Channels, ClientChannel, Listener, Message, NoChannels, OneChannel};
pub use listener::{PlainAnswer, PlainAnswered, Serve};
pub use message::{
    Answer, Answered, CALL_WORDS, CAPABILITY_WORDS, Postponed, RETURN_WORDS, Reply, Request,
};
pub use objects::{Entry, MAX_OBJECTS, Objects};
pub use sap_channel::{Give, MAX_CAPABILITIES};
pub use sap_message::value::place as place_opaque;
pub use sap_message::{Exception, Kind, Method, reader_options};
pub use waiting::{Answers, Waiting};

use capnp::traits::Owned;

/// Why a call brought no results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The kernel answered instead of the object: the capability called isn't
    /// an endpoint's, or its server is gone or didn't answer.
    Kernel(sap_sys::sys::Error),
    /// The server said why not.
    Exception(Exception),
    /// The reply doesn't make sense.
    Malformed,
    /// The reply is longer than the memory given for it.
    TooLong,
    /// The connection's server is gone.
    Closed,
    /// The connection's deadline has passed (`Connection::set_deadline`).
    TimedOut,
    /// There is a deadline, but the connection's channel has no timer.
    NoTimer,
    /// As many calls as a connection takes are open (`OPEN_CALLS`).
    TooManyOpen,
    /// The server has too much to read yet for another call, and this end doesn't wait
    /// (`Asker`).
    NoRoom,
}

/// What can be called: an object, whichever way calls reach it.
pub trait Caller {
    /// Call `method` with the params `build` writes, and wait for its reply.
    /// Both messages use `words`: the call's needs `CALL_WORDS` and its
    /// params, the reply `RETURN_WORDS` and the results, each with
    /// `CAPABILITY_WORDS` more per capability. Params that don't fit panic.
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error>;
}

/// What calls can be started on without waiting for each.
pub trait Start {
    /// Start calling `method`. `words` is only used to write the call.
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error>;
}

impl<C: Caller> Caller for &mut C {
    fn call<'m, P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &'m mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Reply<'m, R>, Error> {
        (**self).call::<P, R>(method, words, build)
    }
}

impl<C: Start> Start for &mut C {
    fn start<P: Owned, R: Owned>(
        &mut self,
        method: Method,
        words: &mut [u64],
        build: impl FnOnce(P::Builder<'_>, &mut Gives),
    ) -> Result<Question<R>, Error> {
        (**self).start::<P, R>(method, words, build)
    }
}

impl From<sap_channel::Error> for Error {
    fn from(error: sap_channel::Error) -> Self {
        match error {
            sap_channel::Error::Closed => Error::Closed,
            sap_channel::Error::Corrupt => Error::Malformed,
            sap_channel::Error::TimedOut => Error::TimedOut,
            sap_channel::Error::NoTimer => Error::NoTimer,
        }
    }
}
