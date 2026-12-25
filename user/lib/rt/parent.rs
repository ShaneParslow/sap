//! What a program hears from its parent: that it is to finish.
//!
//! A program that says so in its schema (`$Component.finishes`) is asked to, by a signal,
//! before it is ended (`Instance.finish` in `interfaces/system/supervisor.capnp`). A server
//! hears of it between calls (`sap_rpc::Serve::finish`), once its notification is bound to
//! its thread (`channels::Acceptor::hear_parent`, or by itself with `notification`).
//! Another program waits here.

use sap_channel::signal;
use sap_process::parent;
use sap_sys::notification;

use crate::channels::{Error, call};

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
