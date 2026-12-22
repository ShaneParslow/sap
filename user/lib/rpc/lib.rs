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
//! - `direct` carries a call in the kernel's CALL and its answer in the
//!   REPLY, on a capability to the object: `Object` for the caller, `Listener`
//!   for the server.
//!
//! What differs from Cap'n Proto RPC between machines, all of it allowed by
//! the protocol: a kernel capability in a message is a descriptor of kind
//! `none` whose `attachedFd` is its place beside the message, and a call on
//! an object's own capability has question 0 and target `importedCap` 0.
//!
//! TODO: calls over a channel (`sap-channel`), for messages longer than a
//! kernel call takes and several calls at once; objects that are ids of a
//! connection; giving a call up; pipelining.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod capabilities;
mod direct;
mod exception;
mod message;

/// Generated from `interfaces/system/rpc.capnp`.
#[allow(clippy::all, dead_code)]
mod rpc_capnp {
    include!(concat!(env!("OUT_DIR"), "/rpc_capnp.rs"));
}

pub use capabilities::{Capabilities, Gives, Window};
pub use direct::{LABEL, Listener, Object};
pub use exception::{Exception, Kind};
pub use message::{
    Answer, Answered, CALL_WORDS, CAPABILITY_WORDS, Method, RETURN_WORDS, Reply, Request,
};
pub use sap_channel::{Give, MAX_CAPABILITIES};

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
