//! Making room for the manager's records, of blocks and of accounts, with memory of
//! the pool itself, and giving back what they no longer need.
//!
//! It happens between calls (`Accounts::keep_room`), so that a call finds room
//! for what it adds and nothing has to grow in the middle of one: a shelf for the
//! records of blocks is itself made of blocks, which have records.
//!
//! A shelf with few blocks left on it is emptied, by moving their records to
//! others, as only the pool names them. An account's record can't move: its index
//! is in the badge of capabilities others have. A shelf of accounts goes once all
//! of them have ended.
//! TODO: name accounts by something looked up instead, if shelves held by a few
//! accounts turn out to matter. Until then, what is held is at most what the most
//! accounts there were at a time have paid for.

use sap_interfaces::memory_capnp::Status;
use sap_process::process_slot;
use sap_rt::untyped;

use crate::accounts::{Accounts, OWN};
use crate::pool::{ANYWHERE, Block};
use crate::table::{CNODE_BITS, ENTRIES, Objects, PAGE_BITS, Table};

/// How many pairs of blocks there is always room for, if there is memory: more
/// than splitting the largest block down to the smallest takes, twice.
const PAIRS_KEPT: usize = 64;

/// The same for accounts: more than a call makes.
const ACCOUNTS_KEPT: usize = 8;

/// How much more room there must be than that, after a shelf has gone, for it to
/// go, so that it isn't needed back at once.
const SLACK: usize = ENTRIES / 2;

/// Give `table` a first shelf, which stays, from the manager's own untyped memory:
/// the pool can give none before it has records.
pub fn add_first_shelf<T>(table: &mut Table<T>) {
    let objects = Objects::new(|object_type, size_bits, slot| {
        untyped::retype(process_slot::UNTYPED, object_type, size_bits, slot, 1)
    });
    let objects = objects.expect("memory: memory for its first records");
    let added = table.add_shelf(objects, None);
    added.expect("memory: its first records");
}

impl Accounts {
    /// Make room for the records of the next call, and give back what is more
    /// than enough. Without memory for more, there is what there is, and the call
    /// that finds none left is refused.
    pub fn keep_room(&mut self) {
        while self.pool.pairs.unused() < PAIRS_KEPT && self.add_shelf(|all| &mut all.pool.pairs) {}
        while self.accounts.unused() < ACCOUNTS_KEPT && self.add_shelf(|all| &mut all.accounts) {}

        // Account shelves first: they give blocks back.
        while self.accounts.unused() >= ACCOUNTS_KEPT + SLACK + ENTRIES
            && let Some((shelf, ENTRIES)) = self.accounts.emptiest_shelf()
        {
            self.give_back(shelf, |all| &mut all.accounts);
        }
        while self.pool.pairs.unused() >= PAIRS_KEPT + SLACK + ENTRIES
            && let Some((shelf, _)) = self.pool.pairs.emptiest_shelf()
        {
            self.move_blocks(shelf);
            self.give_back(shelf, |all| &mut all.pool.pairs);
        }
    }

    /// Add a shelf to `table`, from the pool; whether it worked.
    fn add_shelf<T: 'static>(&mut self, table: impl Fn(&mut Accounts) -> &mut Table<T>) -> bool {
        let Ok(chunks) = self.own_chunks() else {
            return false;
        };

        let mut from = chunks.iter();
        let hand = self.pool.hand;
        let objects = Objects::new(|object_type, size_bits, slot| {
            let (block, _) = from.next().expect("memory: a chunk for each object");
            let place = self.pool.slot(*block);
            hand.hold(place, |memory| {
                untyped::retype(memory, object_type, size_bits, slot, 1)
            })
        });
        let ids = chunks.map(|(_, id)| id);
        let added = match objects {
            Some(objects) => {
                let added = table(self).add_shelf(objects, Some(ids));
                if added.is_err() {
                    objects.delete();
                }
                added.is_ok()
            }
            None => false,
        };
        if !added {
            self.release_chunks(ids);
        }
        added
    }

    /// The chunks for the two objects of a shelf, the CNode's first.
    fn own_chunks(&mut self) -> Result<[(Block, u64); 2], Status> {
        let cnode = self.allocate(OWN, CNODE_BITS, ANYWHERE)?;
        match self.allocate(OWN, PAGE_BITS, ANYWHERE) {
            Ok(page) => Ok([cnode, page]),
            Err(status) => {
                self.release(OWN, cnode.1)?;
                Err(status)
            }
        }
    }

    /// Give the memory of `shelf` of `table`, which is empty, back to the pool.
    fn give_back<T: 'static>(
        &mut self,
        shelf: usize,
        table: impl Fn(&mut Accounts) -> &mut Table<T>,
    ) {
        let removed = table(self).remove_shelf(shelf);
        removed.objects.delete();
        drop(removed.address);
        self.release_chunks(removed.chunks);
    }

    fn release_chunks(&mut self, ids: [u64; 2]) {
        for id in ids {
            let released = self.release(OWN, id);
            released.expect("memory: a chunk of its own");
        }
    }
}
