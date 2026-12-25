//! A channel to one server for as long as the program runs: opened when it is needed,
//! and again after it failed, as the server may have been started again since. With it
//! come the room it is in and the memory it receives into, which it keeps.

use alloc::boxed::Box;
use alloc::vec;
use core::ptr::NonNull;

use sap_rpc::{Connection, Stash, Window};

use super::{Error, MAX_ANSWER, Room};
use crate::slots;

/// The longest message that arrives on it: an answer, with some words around it.
const BUFFER: usize = MAX_ANSWER + 32;

/// A channel to a server, if it is open, and what it needs.
pub struct ToServer {
    /// Both are there for good.
    room: &'static Room,
    buffer: NonNull<[u64]>,
    window: Window,
    /// The connection over it, which has the only reference to `buffer`.
    connection: Option<Connection<'static>>,
    /// How many were opened.
    opened: u64,
}

// SAFETY: the room, the buffer and the connection are its own, and nothing about them is
// a thread's: they are memory of the program's, and slots.
unsafe impl Send for ToServer {}

impl ToServer {
    /// Not open yet. It is mapped at `address`, whose gigabyte it has for itself
    /// (`Room::new`), and the capabilities in answers arrive in `window`. What this
    /// allocates is never given back.
    pub fn new(address: usize, window: Window) -> Result<Self, Error> {
        let first = slots::alloc_range(Room::slots(1)).ok_or(Error::NoSlot)?;
        let room = Room::new(first, address, 1)?;
        Ok(ToServer {
            room: Box::leak(Box::new(room)),
            buffer: NonNull::from(Box::leak(vec![0; BUFFER].into_boxed_slice())),
            window,
            connection: None,
            opened: 0,
        })
    }

    /// Open it to the server that the capability in slot `server` calls, in place of the
    /// one that is open. It is a connection to nothing at first (`Connection::adopt`).
    pub fn open(&mut self, server: usize) -> Result<(), Error> {
        self.close();
        // SAFETY: memory that is there for good. The last reference made here went with
        // the connection that had it: `with` doesn't let that out.
        let buffer = unsafe { self.buffer.as_mut() };
        let opened = self.room.open(0, server, buffer)?;
        self.connection = Some(opened.connect(self.window, Stash::none()));
        self.opened += 1;
        Ok(())
    }

    /// Give it back, if it is open.
    pub fn close(&mut self) {
        self.connection = None;
    }

    /// Which of the channels opened here is open now: what was imported on another is
    /// nothing on this one.
    pub fn current(&self) -> Option<u64> {
        self.connection.is_some().then_some(self.opened)
    }

    /// Have `run` use the connection, if it is open. It closes the channel (`close`) when
    /// that fails.
    ///
    /// `run` takes one of any lifetime, so that it can't put another in its place.
    pub fn with<R>(&mut self, run: impl for<'c> FnOnce(&mut Connection<'c>) -> R) -> Option<R> {
        self.connection.as_mut().map(run)
    }
}
