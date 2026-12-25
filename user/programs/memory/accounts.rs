//! The accounts: who is charged for memory, and what each may hold. They are
//! a tree, whose root has all the RAM, and an account's use counts for every
//! account above it; the chunks themselves all come from one pool
//! (`crate::pool`).
//!
//! A child account is made either by the account's holder or through the
//! account's control, by whoever controls it. The first kind is the holder's,
//! and goes when the account is emptied. The second is the controller's:
//! emptying the account leaves it, and when the account ends, it moves up to
//! the account above, which counted it already. A supervisor keeps memory that
//! way, on a component's budget, which others may still use once the component
//! is gone.
//!
//! The manager's own records take memory of the pool too (`crate::room`), held by
//! an account of its own, `OWN`. Nobody can use up the machine with them: an
//! account costs the one it is a child of `ACCOUNT_COST`, more than its record
//! takes. A chunk's record costs its holder nothing, and is small beside the
//! chunk; a reservation sets aside that much more than itself (`with_records`),
//! so what is promised can be had with its records.
//!
//! TODO: limit how deep accounts nest: allocating visits every account above.

use alloc::vec::Vec;

use sap_interfaces::memory_capnp::{ACCOUNT_COST, Status};
use sap_rt::abi::rights;
use sap_rt::cnode::SlotRef;
use sap_rt::endpoint::Give;
use sap_rt::slots::slot;

use crate::pool::{Block, Pool, State};
use crate::table::{ENTRY_SIZE, Key, Table};

/// The smallest and largest chunks.
const MIN_BITS: u8 = 12;
const MAX_BITS: u8 = 40;

const HOLDER_RIGHTS: usize = rights::WRITE | rights::GRANT_REPLY;
const CONTROLLER_RIGHTS: usize = rights::WRITE | rights::GRANT_REPLY;

/// Where the records of the accounts are mapped.
const ACCOUNTS: usize = 0x0b_0000_0000;

/// The root account, and the manager's own.
pub const ROOT: usize = 0;
pub const OWN: usize = 1;

/// Of memory set aside, one part in this many is for the records of its chunks.
/// At the worst, all of it in the smallest chunks, each takes a pair of blocks.
const RECORDS_SHARE: u64 = 16;

const _: () = assert!(ENTRY_SIZE as u64 <= ACCOUNT_COST);
const _: () = assert!(ENTRY_SIZE as u64 * RECORDS_SHARE <= 1 << MIN_BITS);

type Result<T> = core::result::Result<T, Status>;

/// An account. The manager's capabilities to it, which copies are given of, are in
/// its entry's slots: the account's own, then its control's. The root's are
/// empty, as the root task made those.
pub struct Account {
    pub reservation: u64,
    pub limit: u64,
    /// Bytes of the chunks it holds itself and the cost of its children, and with
    /// what its descendants hold.
    own: u64,
    pub used: u64,
    /// What its children's reservations take of its own.
    reserved_by_children: u64,
    /// The account it is a child of; none for the root.
    parent: Option<Key>,
    /// The first of its children, and its neighbours among its parent's.
    first_child: Option<Key>,
    next: Option<Key>,
    previous: Option<Key>,
    /// The first of the chunks it holds itself.
    first_chunk: Option<Block>,
    /// Whether it was made through its parent's control.
    is_controllers: bool,
}

/// The accounts, named by index, and the pool behind them.
pub struct Accounts {
    /// The receive side of the manager's endpoint, with all rights.
    endpoint: usize,
    pub accounts: Table<Account>,
    pub pool: Pool,
    next_id: u64,
    /// How much of what is free in the pool is promised to accounts.
    set_aside: u64,
}

/// What the pool holds, for `MemoryStatus`.
pub struct Books {
    pub total: u64,
    pub free: u64,
    /// What accounts hold, but for the manager's own.
    pub held: u64,
    pub records: u64,
}

/// The badge of the capability to account `index`; its control's is one more.
fn badge(index: usize) -> u64 {
    (index as u64 + 1) * 2
}

/// The account that `badge` stands for, and whether it is for its control.
pub fn named_by(badge: u64) -> (usize, bool) {
    (((badge / 2) as usize).wrapping_sub(1), badge % 2 == 1)
}

/// `bytes` and what the records of their chunks may take.
fn with_records(bytes: u64) -> u64 {
    bytes + bytes / RECORDS_SHARE
}

impl Account {
    /// An account that holds nothing, a child of `parent`.
    fn new(parent: Option<usize>, reservation: u64, limit: u64, is_controllers: bool) -> Account {
        Account {
            reservation,
            limit,
            own: 0,
            used: 0,
            reserved_by_children: 0,
            parent: parent.map(Key::new),
            first_child: None,
            next: None,
            previous: None,
            first_chunk: None,
            is_controllers,
        }
    }

    /// What it has reserved and not yet used itself or given its children.
    fn unused_reservation(&self) -> u64 {
        let taken = self.reserved_by_children + self.own;
        self.reservation.saturating_sub(taken)
    }

    /// What is set aside for it in the pool. The root's reservation is the pool
    /// itself.
    fn set_aside(&self) -> u64 {
        match self.parent {
            Some(_) => with_records(self.unused_reservation()),
            None => 0,
        }
    }
}

impl Accounts {
    /// The root account, with all of `pool`, and the manager's own under it, for
    /// capabilities to `endpoint`. There is no room for their records yet: the
    /// caller makes some, then calls `add_first`.
    pub fn new(endpoint: usize, pool: Pool) -> Self {
        Accounts {
            endpoint,
            accounts: Table::new(ACCOUNTS),
            pool,
            next_id: 1,
            set_aside: 0,
        }
    }

    /// Add the root account and the manager's own.
    pub fn add_first(&mut self) {
        let total = self.pool.total;
        let root = self
            .accounts
            .insert(Account::new(None, total, total, false));
        assert_eq!(root, Some(ROOT), "memory: the root account");
        let own = self.insert(Account::new(Some(ROOT), 0, total, true));
        assert_eq!(own, Some(OWN), "memory: its own account");
    }

    /// Account `index`, if there is one.
    pub fn get(&self, index: usize) -> Option<&Account> {
        self.accounts.get(index)
    }

    /// Change account `index` with `change`, and what is set aside with it.
    fn change(&mut self, index: usize, change: impl FnOnce(&mut Account)) {
        let account = &mut self.accounts[index];
        let before = account.set_aside();
        change(account);
        self.set_aside = self.set_aside + account.set_aside() - before;
    }

    /// The account above `index`.
    fn parent(&self, index: usize) -> Option<usize> {
        self.accounts[index].parent.map(Key::index)
    }

    /// Whether `size` more would take account `index` or one above it over its
    /// limit.
    fn is_over_limit(&self, index: usize, size: u64) -> bool {
        let mut chain = core::iter::successors(Some(index), |&at| self.parent(at));
        chain.any(|at| self.accounts[at].used + size > self.accounts[at].limit)
    }

    /// Count `size` bytes that account `index` holds itself, for it and those above.
    fn charge(&mut self, index: usize, size: u64) {
        self.change(index, |account| account.own += size);
        let mut at = Some(index);
        while let Some(index) = at {
            self.accounts[index].used += size;
            at = self.parent(index);
        }
    }

    /// Undo `charge`.
    fn discharge(&mut self, index: usize, size: u64) {
        self.change(index, |account| account.own -= size);
        let mut at = Some(index);
        while let Some(index) = at {
            self.accounts[index].used -= size;
            at = self.parent(index);
        }
    }

    /// A chunk of 2^`bits` bytes for account `index`: its block and its id.
    pub fn allocate(&mut self, index: usize, bits: u8) -> Result<(Block, u64)> {
        if !(MIN_BITS..=MAX_BITS).contains(&bits) {
            return Err(Status::BadRequest);
        }
        let size = 1u64 << bits;
        if self.is_over_limit(index, size) {
            return Err(Status::OverLimit);
        }

        // Its own unused reservation, then what nobody has reserved. What is set
        // aside has a part for the manager's records.
        let others = match index {
            OWN => 0,
            _ => self.set_aside - self.accounts[index].set_aside(),
        };
        if size > self.pool.free.saturating_sub(others) {
            return Err(Status::OutOfMemory);
        }

        let block = self.pool.take(bits)?;
        let id = self.next_id;
        self.next_id += 1;
        let first = self.accounts[index].first_chunk.replace(block);
        let chunk = State::Out {
            account: Key::new(index),
            next: None,
            previous: None,
            id,
        };
        self.pool.set_state(block, chunk);
        self.pool.link(Some(block), first);
        self.charge(index, size);
        Ok((block, id))
    }

    /// Take back chunk `id` of account `index`.
    pub fn release(&mut self, index: usize, id: u64) -> Result<()> {
        let mut at = self.accounts[index].first_chunk;
        while let Some(block) = at {
            let State::Out {
                next, id: found, ..
            } = self.pool.state(block)
            else {
                break;
            };
            if found == id {
                self.reclaim(block);
                return Ok(());
            }
            at = next;
        }
        Err(Status::NoSuchChunk)
    }

    /// Take chunk `block` back from the account that holds it.
    fn reclaim(&mut self, block: Block) {
        let State::Out {
            account,
            next,
            previous,
            ..
        } = self.pool.state(block)
        else {
            panic!("memory: a chunk that isn't out");
        };
        let account = account.index();
        self.pool.link(previous, next);
        if previous.is_none() {
            self.accounts[account].first_chunk = next;
        }

        let size = self.pool.size(block);
        self.pool.put_back(block);
        self.discharge(account, size);
    }

    /// A child of account `parent`, made through its control if
    /// `is_controllers`: its index.
    pub fn child(
        &mut self,
        parent: usize,
        reservation: u64,
        limit: u64,
        is_controllers: bool,
    ) -> Result<usize> {
        if limit < reservation {
            return Err(Status::BadRequest);
        }
        let above = &self.accounts[parent];
        let unreserved = match above.parent {
            Some(_) => above.unused_reservation(),
            // The root's children are reserved from the pool, beyond what
            // others hold.
            None => {
                let unclaimed = self.pool.free.saturating_sub(self.set_aside);
                let share = unclaimed.div_ceil(RECORDS_SHARE + 1);
                (unclaimed - share).min(above.unused_reservation())
            }
        };
        if reservation > unreserved || limit > above.limit {
            return Err(Status::OverLimit);
        }
        if self.is_over_limit(parent, ACCOUNT_COST) {
            return Err(Status::OverLimit);
        }

        let account = Account::new(Some(parent), reservation, limit, is_controllers);
        let index = self.insert(account).ok_or(Status::Full)?;
        if self.make_capabilities(index).is_err() {
            self.remove(index);
            return Err(Status::Full);
        }
        Ok(index)
    }

    /// Add `account`, first of its parent's children, which pays for it and gives
    /// it its reservation.
    fn insert(&mut self, account: Account) -> Option<usize> {
        let (reservation, set_aside) = (account.reservation, account.set_aside());
        let parent = account.parent.expect("memory: a child account").index();
        let index = self.accounts.insert(account)?;
        self.set_aside += set_aside;
        self.put_under(parent, index);

        self.change(parent, |parent| parent.reserved_by_children += reservation);
        self.charge(parent, ACCOUNT_COST);
        Some(index)
    }

    /// Put account `index` first among the children of `parent`.
    fn put_under(&mut self, parent: usize, index: usize) {
        let next = self.accounts[parent].first_child.replace(Key::new(index));
        if let Some(next) = next {
            self.accounts[next.index()].previous = Some(Key::new(index));
        }
        let account = &mut self.accounts[index];
        account.parent = Some(Key::new(parent));
        account.next = next;
        account.previous = None;
    }

    /// Take account `index` from among the children of its parent.
    fn unlink(&mut self, index: usize) {
        let account = &self.accounts[index];
        let (parent, next, previous) = (account.parent, account.next, account.previous);
        if let Some(next) = next {
            self.accounts[next.index()].previous = previous;
        }
        match (previous, parent) {
            (Some(previous), _) => self.accounts[previous.index()].next = next,
            (None, Some(parent)) => self.accounts[parent.index()].first_child = next,
            (None, None) => {}
        }
    }

    /// Mint the manager's capabilities to account `index`.
    fn make_capabilities(&self, index: usize) -> core::result::Result<(), sap_rt::sys::Error> {
        let [account, control] = self.capabilities(index);
        let endpoint = slot(self.endpoint);
        account.mint_from(endpoint, HOLDER_RIGHTS, badge(index))?;
        control.mint_from(endpoint, CONTROLLER_RIGHTS, badge(index) + 1)
    }

    /// The slots of the manager's capabilities to account `index`: the account's
    /// and its control's.
    pub fn capabilities(&self, index: usize) -> [SlotRef; 2] {
        [0, 1].map(|which| self.accounts.slot(index, which))
    }

    /// Copies of the capabilities in `places`, to answer a call with.
    pub fn give<const N: usize>(&self, places: [SlotRef; N]) -> Result<Vec<Give>> {
        self.pool.hand.copies(places).map_err(|_| Status::Full)
    }

    /// Empty account `index`: release its own chunks and end its holder's
    /// children, with everything under them.
    pub fn revoke(&mut self, index: usize) {
        self.release_own(index);
        let mut at = self.accounts[index].first_child;
        while let Some(child) = at {
            let child = child.index();
            at = self.accounts[child].next;
            if !self.accounts[child].is_controllers {
                self.end_with_all(child);
            }
        }
    }

    /// Release the chunks account `index` holds itself.
    fn release_own(&mut self, index: usize) {
        while let Some(block) = self.accounts[index].first_chunk {
            self.reclaim(block);
        }
    }

    /// End account `index` and every account under it, the lowest first. Those
    /// a holder made through its own child's control are its own all the same.
    /// A loop, since a holder decides how deep its accounts go.
    fn end_with_all(&mut self, index: usize) {
        let mut at = index;
        loop {
            if let Some(child) = self.accounts[at].first_child {
                at = child.index();
                continue;
            }

            let parent = self.parent(at);
            self.release_own(at);
            self.remove(at);
            match parent {
                Some(parent) if at != index => at = parent,
                _ => return,
            }
        }
    }

    /// Empty account `index`, not the root, then end it: its capabilities stop
    /// working. The children left are its controller's, and move up to its
    /// parent. They fit there: what they use and reserve was counted for it
    /// through this account. There they are whoever's this account was.
    pub fn end(&mut self, index: usize) {
        self.revoke(index);
        let parent = self.parent(index).expect("memory: ending the root");
        let is_controllers = self.accounts[index].is_controllers;

        while let Some(child) = self.accounts[index].first_child {
            let child = child.index();
            let reservation = self.accounts[child].reservation;
            self.unlink(child);
            self.put_under(parent, child);
            self.accounts[child].is_controllers = is_controllers;

            // What it uses still counts for the parent and those above.
            self.change(index, |account| {
                account.reserved_by_children -= reservation;
                account.own -= ACCOUNT_COST;
            });
            self.change(parent, |parent| {
                parent.reserved_by_children += reservation;
                parent.own += ACCOUNT_COST;
            });
        }
        self.remove(index);
    }

    /// Remove account `index`, which holds nothing itself and has no children, with
    /// the capabilities to it, and give its reservation and cost back.
    fn remove(&mut self, index: usize) {
        for capability in self.capabilities(index) {
            let _ = capability.revoke();
            let _ = capability.delete();
        }
        self.unlink(index);

        let account = self.accounts.take(index);
        self.set_aside -= account.set_aside();
        let parent = account.parent.expect("memory: removing the root").index();
        self.change(parent, |parent| {
            parent.reserved_by_children -= account.reservation;
        });
        self.discharge(parent, ACCOUNT_COST);
    }

    /// Set the limit of account `index`.
    pub fn set_limit(&mut self, index: usize, limit: u64) -> Result<()> {
        let parent = self.parent(index).map(|parent| self.accounts[parent].limit);
        if limit < self.accounts[index].reservation {
            return Err(Status::BadRequest);
        }
        if limit > parent.unwrap_or(self.pool.total) {
            return Err(Status::OverLimit);
        }
        self.accounts[index].limit = limit;
        Ok(())
    }

    /// Empty `shelf` of the pool's table: move what is on it to others, which have
    /// room.
    pub fn move_blocks(&mut self, shelf: usize) {
        for pair in Table::<Account>::entries_of(shelf) {
            if self.pool.pairs.get(pair).is_none() {
                continue;
            }
            let moved = self.pool.move_pair(pair, shelf);
            let to = moved.expect("memory: room on another shelf");
            for block in [0, 1].map(|half| Block::new(to, half)) {
                let state = self.pool.state(block);
                if let State::Out {
                    account,
                    previous: None,
                    ..
                } = state
                {
                    self.accounts[account.index()].first_chunk = Some(block);
                }
            }
        }
    }

    /// What the pool holds. What is out is counted from the blocks, so that it adds
    /// up only if `Pool::free` is right.
    pub fn books(&self) -> Books {
        let mut books = Books {
            total: self.pool.total,
            free: self.pool.free,
            held: 0,
            records: 0,
        };
        for (_, pair) in self.pool.pairs.iter() {
            for half in &pair.halves {
                let count = match half {
                    State::Out { account, .. } if account.index() == OWN => &mut books.records,
                    State::Out { .. } => &mut books.held,
                    State::Free | State::Split(_) | State::Absent => continue,
                };
                *count += 1 << pair.bits();
            }
        }
        books
    }
}
