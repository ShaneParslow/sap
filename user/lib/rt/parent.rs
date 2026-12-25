//! What a program asks its parent, and hears from it: that it is to finish.
//!
//! A program that says so in its schema (`$Component.finishes`) is asked to, by a signal,
//! before it is ended (`Instance.finish` in `interfaces/system/supervisor.capnp`). A server
//! hears of it between calls (`sap_rpc::Serve::finish`), once its notification is bound to
//! its thread (`channels::Acceptor::hear_parent`, or by itself with `notification`).
//! Another program waits here.

use sap_channel::signal;
use sap_process::{parent, process_slot};
use sap_sys::endpoint::{self, Give};
use sap_sys::{notification, sys};

use crate::slots::slot;

/// Why the parent didn't do what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Refused,
    Kernel(sys::Error),
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// Put the program's notification into the empty slot `to`: what the channels to its
/// exports signal, and its parent.
pub fn notification(to: usize) -> Result<(), Error> {
    let (_, capabilities) = call(parent::NOTIFICATION, &[], &[], to, 1)?;
    if capabilities != 1 {
        return Err(Error::Refused);
    }
    Ok(())
}

/// Wait until the program is to finish. `own` is the slot of its notification, which
/// signals nothing else that matters.
pub fn wait_to_finish(own: usize) -> Result<(), Error> {
    while notification::wait(own)? & signal::FINISH == 0 {}
    Ok(())
}

/// Call the parent, with `label`, `words` and `gives`: the words
/// of its answer, and how many capabilities came with it, of at most `count`
/// into the slots from `first`.
pub(crate) fn call(
    label: usize,
    words: &[u64],
    gives: &[Give],
    first: usize,
    count: usize,
) -> Result<([u64; 2], usize), Error> {
    call_at(process_slot::PARENT, label, words, gives, first, count)
}

/// The same for the parent that the capability in slot `parent` calls.
pub(crate) fn call_at(
    parent: usize,
    label: usize,
    words: &[u64],
    gives: &[Give],
    first: usize,
    count: usize,
) -> Result<([u64; 2], usize), Error> {
    // The thread's own receive window is put back afterwards.
    let (programs, programs_count) = endpoint::receive_window();
    endpoint::set_receive_window(slot(first), count);
    let mut out = [0; 2];
    let reply = endpoint::call(parent, label, words, gives, &mut out);
    endpoint::set_receive_window(programs, programs_count);

    let info = reply?.info;
    if info.label() != 0 {
        return Err(Error::Refused);
    }
    Ok((out, info.extra_caps()))
}
