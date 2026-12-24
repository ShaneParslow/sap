//! What the threads of this program say to each other.
//!
//! The main one has all that is remembered of the other machine, and never waits for
//! anything but the next event (`bridge`). The calls on sap's objects are for others,
//! which may wait: one has the channel to the first object's server (`on_channel`), and as
//! many as are needed call through the kernel (`by_kernel`). One more reads from the port.

use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_remote::CallId;
use sap_rpc::{Exception, Import, Method};
use sap_rt::queue::Queue;

use crate::held::{Held, Incoming, Outgoing, Struct};

/// For the main thread.
pub enum Event {
    /// These bytes came from the port. The next are read once these are dealt with.
    Received(Vec<u8>),
    /// A call has been made.
    Done(Done),
    /// An object with this number, on that channel, isn't in use any more.
    Unused(u64, Import),
}

/// A call of the other machine's to make.
pub struct Call {
    /// The connection it came on, and what it is there.
    pub connection: u64,
    pub id: CallId,
    pub object: Arc<Held>,
    pub method: Method,
    pub params: Struct<Outgoing>,
}

/// A call that was made, and what came of it.
pub struct Done {
    pub call: Call,
    pub results: Result<Struct<Incoming>, Exception>,
}

/// For the thread that has the channel.
pub enum Job {
    Call(Call),
    /// Tell the server that an object with this number, on that channel, isn't in use any
    /// more.
    Release(u64, Import),
}

/// A queue whose thread, or threads, wait for it on `notification`.
pub struct Jobs<T> {
    pub queue: Queue<T>,
    pub notification: usize,
}

impl<T> Jobs<T> {
    /// The next, once there is one.
    pub fn next(&self) -> T {
        self.queue.take(self.notification)
    }
}
