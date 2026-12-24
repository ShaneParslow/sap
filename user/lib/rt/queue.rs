//! A queue between threads of a program: any of them puts something in, and one or more
//! take it out.

use alloc::collections::VecDeque;

use sap_sys::abi::rights;
use sap_sys::notification;

use crate::slots::{self, slot};
use crate::sync::Mutex;

/// A capability that signals `notification`, the one of a server's thread, so that its
/// `sap_rpc::Listener` hears it as something of the server's own (`Serve::signalled`). None
/// if there is no slot for it.
pub fn server_signal(notification: usize) -> Option<usize> {
    let signal = slots::alloc()?;
    let own = sap_channel::signal::OWN;
    let minted = slot(signal).mint_from(slot(notification), rights::WRITE, own);
    minted.expect("queue: a signal of the server's own");
    Some(signal)
}

/// Things from some threads for others, in order.
pub struct Queue<T> {
    items: Mutex<VecDeque<T>>,
    /// The capability that signals whoever takes them.
    signal: usize,
}

impl<T> Queue<T> {
    /// An empty one, which signals `signal` when something is added. `lock` is a
    /// notification of its own, for its lock.
    pub fn new(signal: usize, lock: usize) -> Self {
        let items = Mutex::new(VecDeque::new());
        items.set_notification(lock);
        Queue { items, signal }
    }

    pub fn add(&self, item: T) {
        self.items.lock().push_back(item);
        self.signal();
    }

    /// The next, if there is one.
    pub fn try_take(&self) -> Option<T> {
        self.items.lock().pop_front()
    }

    /// The next, waiting for it on `notification`, which is what is signalled when there
    /// is one. Several threads may wait at once.
    pub fn take(&self, notification: usize) -> T {
        loop {
            let mut items = self.items.lock();
            if let Some(item) = items.pop_front() {
                let has_more = !items.is_empty();
                drop(items);
                // Signals that came together woke only one thread: wake the next.
                if has_more {
                    self.signal();
                }
                return item;
            }
            drop(items);
            notification::wait(notification).expect("queue: wait");
        }
    }

    fn signal(&self) {
        notification::signal(self.signal).expect("queue: signal");
    }
}
