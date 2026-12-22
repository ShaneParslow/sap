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
//! TODO: limit how many accounts and chunks an account may have: each takes two
//! slots of the manager's, so a component can use them all up, and then
//! nobody gets memory.

use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::memory_capnp::Status;
use sap_rt::abi::rights;
use sap_rt::slots;

use crate::pool::{Pool, State};
use crate::slot;

/// The smallest and largest chunks.
const MIN_BITS: u8 = 12;
const MAX_BITS: u8 = 40;

const HOLDER_RIGHTS: usize = rights::WRITE | rights::GRANT_REPLY;
const CONTROLLER_RIGHTS: usize = rights::WRITE | rights::GRANT_REPLY;

type Result<T> = core::result::Result<T, Status>;

pub struct Account {
    /// The account it is a child of; none for the root.
    parent: Option<usize>,
    pub reservation: u64,
    pub limit: u64,
    /// Bytes of the chunks it holds itself, and with its descendants'.
    own: u64,
    pub used: u64,
    /// What its children's reservations take of its own.
    reserved_by_children: u64,
    /// Whether it was made through its parent's control.
    is_controllers: bool,
    /// The manager's badged capabilities to it; 0 for the root's.
    pub account_cap: usize,
    pub control_cap: usize,
    is_alive: bool,
}

/// The accounts, named by index, the root at 0, and the pool behind them.
pub struct Accounts {
    /// The receive side of the manager's endpoint, with all rights.
    endpoint: usize,
    accounts: Vec<Account>,
    pub pool: Pool,
    next_id: u64,
}

/// The badge of the capability to account `index`; its control's is one more.
fn badge(index: usize) -> usize {
    (index + 1) * 2
}

/// The account that `badge` stands for, and whether it is for its control.
pub fn named_by(badge: usize) -> (usize, bool) {
    ((badge / 2).wrapping_sub(1), badge % 2 == 1)
}

impl Accounts {
    /// The root account alone, with all of `pool`, for capabilities to
    /// `endpoint`.
    pub fn new(endpoint: usize, pool: Pool) -> Self {
        let root = Account {
            parent: None,
            reservation: pool.total,
            limit: pool.total,
            own: 0,
            used: 0,
            reserved_by_children: 0,
            is_controllers: false,
            account_cap: 0,
            control_cap: 0,
            is_alive: true,
        };
        Accounts {
            endpoint,
            accounts: vec![root],
            pool,
            next_id: 1,
        }
    }

    /// Account `index`, if there is one.
    pub fn get(&self, index: usize) -> Option<&Account> {
        self.accounts.get(index).filter(|account| account.is_alive)
    }

    /// What account `index` has reserved and not yet used for its own chunks
    /// or given its children: set aside from the pool for it. The root's is
    /// the pool itself.
    fn unused_reservation(&self, index: usize) -> u64 {
        let account = &self.accounts[index];
        if account.parent.is_none() || !account.is_alive {
            return 0;
        }
        account
            .reservation
            .saturating_sub(account.reserved_by_children + account.own)
    }

    fn set_aside(&self) -> u64 {
        (0..self.accounts.len())
            .map(|index| self.unused_reservation(index))
            .sum()
    }

    /// Account `index` and those above it.
    fn chain(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        core::iter::successors(Some(index), |&at| self.accounts[at].parent)
    }

    /// A chunk of 2^`bits` bytes for account `index`: its block and its id.
    pub fn allocate(&mut self, index: usize, bits: u8) -> Result<(usize, u64)> {
        if !(MIN_BITS..=MAX_BITS).contains(&bits) {
            return Err(Status::BadRequest);
        }
        let size = 1u64 << bits;
        let is_over = |at: usize| self.accounts[at].used + size > self.accounts[at].limit;
        if self.chain(index).any(is_over) {
            return Err(Status::OverLimit);
        }

        // Its own unused reservation, then what nobody has reserved.
        let others = self.set_aside() - self.unused_reservation(index);
        if size > self.pool.free - others {
            return Err(Status::OutOfMemory);
        }

        let id = self.next_id;
        let block = self.pool.take(bits, index, id)?;
        self.next_id += 1;
        self.accounts[index].own += size;
        for at in self.chain(index).collect::<Vec<_>>() {
            self.accounts[at].used += size;
        }
        Ok((block, id))
    }

    /// Take back chunk `id` of account `index`.
    pub fn release(&mut self, index: usize, id: u64) -> Result<()> {
        let mut chunks = self.pool.chunks();
        let chunk = chunks.find(|&(_, account, named)| account == index && named == id);
        let (block, ..) = chunk.ok_or(Status::NoSuchChunk)?;
        drop(chunks);
        self.reclaim(block);
        Ok(())
    }

    /// Take chunk `block` back from the account that holds it.
    fn reclaim(&mut self, block: usize) {
        let State::Out { account, .. } = self.pool.blocks[block].state else {
            return;
        };
        let size = 1u64 << self.pool.blocks[block].bits;
        self.pool.put_back(block);

        self.accounts[account].own -= size;
        for at in self.chain(account).collect::<Vec<_>>() {
            self.accounts[at].used -= size;
        }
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
        let unreserved = if above.parent.is_none() {
            // The root's children are reserved from the pool, beyond what
            // others hold.
            let unclaimed = self.pool.free - self.set_aside();
            unclaimed.min(above.reservation - above.reserved_by_children)
        } else {
            self.unused_reservation(parent)
        };
        if reservation > unreserved || limit > above.limit {
            return Err(Status::OverLimit);
        }

        let unused = self.accounts.iter().position(|account| !account.is_alive);
        let index = unused.unwrap_or(self.accounts.len());
        let (account_cap, control_cap) = self.make_caps(index)?;
        let account = Account {
            parent: Some(parent),
            reservation,
            limit,
            own: 0,
            used: 0,
            reserved_by_children: 0,
            is_controllers,
            account_cap,
            control_cap,
            is_alive: true,
        };
        match self.accounts.get_mut(index) {
            Some(unused) => *unused = account,
            None => self.accounts.push(account),
        }
        self.accounts[parent].reserved_by_children += reservation;
        Ok(index)
    }

    /// The manager's capabilities to account `index`, which copies are given
    /// of: the account's own and its control's.
    fn make_caps(&self, index: usize) -> Result<(usize, usize)> {
        let caps = slots::alloc_range(2).ok_or(Status::Full)?;
        let endpoint = slot(self.endpoint);
        let account = slot(caps).mint_from(endpoint, HOLDER_RIGHTS, badge(index));
        let control = slot(caps + 1).mint_from(endpoint, CONTROLLER_RIGHTS, badge(index) + 1);
        if account.is_err() || control.is_err() {
            let _ = slot(caps).delete();
            slots::free_range(caps, 2);
            return Err(Status::Full);
        }
        Ok((caps, caps + 1))
    }

    /// Whether account `index` is a child of `parent`.
    fn is_child(&self, index: usize, parent: usize) -> bool {
        let account = &self.accounts[index];
        account.is_alive && account.parent == Some(parent)
    }

    /// A child of account `parent`, if it has any.
    fn first_child(&self, parent: usize) -> Option<usize> {
        (0..self.accounts.len()).find(|&index| self.is_child(index, parent))
    }

    /// The children of account `parent`.
    fn children(&self, parent: usize) -> Vec<usize> {
        (0..self.accounts.len())
            .filter(|&index| self.is_child(index, parent))
            .collect()
    }

    /// Empty account `index`: release its own chunks and end its holder's
    /// children, with everything under them.
    pub fn revoke(&mut self, index: usize) {
        self.release_own(index);
        for child in self.children(index) {
            if !self.accounts[child].is_controllers {
                self.end_with_all(child);
            }
        }
    }

    /// Release the chunks account `index` holds itself.
    fn release_own(&mut self, index: usize) {
        let chunks = self.pool.chunks();
        let own = chunks.filter(|&(_, account, _)| account == index);
        for (block, ..) in own.collect::<Vec<_>>() {
            self.reclaim(block);
        }
    }

    /// End account `index` and every account under it, the lowest first. Those
    /// a holder made through its own child's control are its own all the same.
    /// A loop, since a holder decides how deep its accounts go.
    fn end_with_all(&mut self, index: usize) {
        let mut at = index;
        loop {
            if let Some(child) = self.first_child(at) {
                at = child;
                continue;
            }

            let parent = self.accounts[at].parent;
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
        let parent = self.accounts[index].parent;
        let is_controllers = self.accounts[index].is_controllers;
        let children = self.children(index);
        self.remove(index);

        for child in children {
            let account = &mut self.accounts[child];
            account.parent = parent;
            account.is_controllers = is_controllers;
            let reservation = account.reservation;
            if let Some(parent) = parent {
                self.accounts[parent].reserved_by_children += reservation;
            }
        }
    }

    /// Remove account `index`, which holds nothing itself, and the
    /// capabilities to it, and give its reservation back.
    fn remove(&mut self, index: usize) {
        let account = &mut self.accounts[index];
        account.is_alive = false;
        for cap in [account.account_cap, account.control_cap] {
            let _ = slot(cap).revoke();
            let _ = slot(cap).delete();
            slots::free(cap);
        }

        let reservation = account.reservation;
        if let Some(parent) = account.parent {
            self.accounts[parent].reserved_by_children -= reservation;
        }
    }

    /// Set the limit of account `index`.
    pub fn set_limit(&mut self, index: usize, limit: u64) -> Result<()> {
        let account = &self.accounts[index];
        let parent = account.parent.map(|parent| self.accounts[parent].limit);
        if limit < account.reservation {
            return Err(Status::BadRequest);
        }
        if limit > parent.unwrap_or(self.pool.total) {
            return Err(Status::OverLimit);
        }
        self.accounts[index].limit = limit;
        Ok(())
    }
}
