//! The refs and the storage accounts, and who pays for what.
//!
//! What an account uses is counted on it and on every account above it, so none
//! of them goes over its limit. What an account itself takes, with its root, is
//! on the account that made it: a new one uses nothing.
//!
//! `collect` and `end` take no memory, so they work when there is none left; for
//! the others, there has to be some (`memory`).

use alloc::collections::{BTreeMap, BTreeSet};
use core::mem;

use sap_interfaces::store_capnp::{ACCOUNT_COST, REF_COST};

use crate::object::Object;
use crate::value::Value;

/// How many accounts may be above one. What an account pays for is counted on
/// each, while others wait.
const MAX_DEPTH: usize = 16;

/// Why something can't be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The object isn't there any more.
    Gone,
    /// It would take an account over its limit.
    OverLimit,
    /// The store itself has no memory for it.
    OutOfMemory,
    /// A limit above that of the account that is to pay.
    LimitTooHigh,
    /// More than `MAX_DEPTH` accounts above one.
    TooDeep,
}

struct Ref {
    account: u64,
    value: Option<Value>,
    /// While `collect` runs: whether it found this one, and the one it found
    /// before, if it hasn't looked through that yet.
    is_reached: bool,
    before: Option<u64>,
}

struct Account {
    /// The account that made it and pays for it; none for the top one.
    parent: Option<u64>,
    root: u64,
    /// Its refs, the root among them, and the accounts it made.
    refs: BTreeSet<u64>,
    children: BTreeSet<u64>,
    used: u64,
    limit: u64,
    /// As a ref's.
    is_reached: bool,
}

/// Every ref and account, by number.
pub struct Graph {
    refs: BTreeMap<u64, Ref>,
    accounts: BTreeMap<u64, Account>,
    /// The number of the next ref or account.
    next: u64,
    top: u64,
}

impl Graph {
    /// With only the top account, which may use `limit` bytes.
    pub fn new(limit: u64) -> Self {
        let mut graph = Graph {
            refs: BTreeMap::new(),
            accounts: BTreeMap::new(),
            next: 1,
            top: 0,
        };
        graph.top = graph.add_account(None, limit);
        graph
    }

    pub fn top(&self) -> u64 {
        self.top
    }

    fn number(&mut self) -> u64 {
        let number = self.next;
        self.next += 1;
        number
    }

    fn add_account(&mut self, parent: Option<u64>, limit: u64) -> u64 {
        let account = self.number();
        let root = self.number();
        self.accounts.insert(
            account,
            Account {
                parent,
                root,
                refs: BTreeSet::new(),
                children: BTreeSet::new(),
                used: 0,
                limit,
                is_reached: false,
            },
        );
        self.add_ref(account, root);
        account
    }

    fn add_ref(&mut self, account: u64, number: u64) {
        self.refs.insert(
            number,
            Ref {
                account,
                value: None,
                is_reached: false,
                before: None,
            },
        );
        self.account_mut(account).refs.insert(number);
    }

    /// An account that is there, as those are that a ref or an account names.
    fn account_mut(&mut self, account: u64) -> &mut Account {
        self.accounts.get_mut(&account).expect("store: an account")
    }

    /// A ref that is there, as those are that an account names.
    fn ref_mut(&mut self, number: u64) -> &mut Ref {
        self.refs.get_mut(&number).expect("store: a ref")
    }

    fn account(&self, account: u64) -> Result<&Account, Error> {
        self.accounts.get(&account).ok_or(Error::Gone)
    }

    /// Whether `object` is still there.
    pub fn has(&self, object: Object) -> bool {
        match object {
            Object::Ref(number) | Object::ReadOnlyRef(number) => self.refs.contains_key(&number),
            Object::Account(number) | Object::Control(number) => {
                self.accounts.contains_key(&number)
            }
        }
    }

    /// Count `bytes` more on `account` and those above it, if all of them may
    /// use that.
    fn charge(&mut self, account: u64, bytes: u64) -> Result<(), Error> {
        let mut next = Some(account);
        while let Some(number) = next {
            let account = self.account(number)?;
            if bytes > account.limit - account.used {
                return Err(Error::OverLimit);
            }
            next = account.parent;
        }

        let mut next = Some(account);
        while let Some(number) = next {
            let account = self.account_mut(number);
            account.used += bytes;
            next = account.parent;
        }
        Ok(())
    }

    /// Count `bytes` less on `account` and those above it.
    fn discharge(&mut self, account: u64, bytes: u64) {
        let mut next = Some(account);
        while let Some(number) = next {
            let account = self.account_mut(number);
            account.used -= bytes;
            next = account.parent;
        }
    }

    /// The root of `account`.
    pub fn root(&self, account: u64) -> Result<u64, Error> {
        Ok(self.account(account)?.root)
    }

    /// What `account` uses, and its limit.
    pub fn usage(&self, account: u64) -> Result<(u64, u64), Error> {
        let account = self.account(account)?;
        Ok((account.used, account.limit))
    }

    /// A new ref of `account`'s.
    pub fn create(&mut self, account: u64) -> Result<u64, Error> {
        self.charge(account, REF_COST)?;
        let number = self.number();
        self.add_ref(account, number);
        Ok(number)
    }

    /// A new account under `parent`, which may use `limit` bytes.
    pub fn child(&mut self, parent: u64, limit: u64) -> Result<u64, Error> {
        if limit > self.account(parent)?.limit {
            return Err(Error::LimitTooHigh);
        }
        let mut above = 1;
        let mut next = self.account(parent)?.parent;
        while let Some(number) = next {
            above += 1;
            next = self.account(number)?.parent;
        }
        if above > MAX_DEPTH {
            return Err(Error::TooDeep);
        }

        self.charge(parent, ACCOUNT_COST)?;
        let child = self.add_account(Some(parent), limit);
        self.account_mut(parent).children.insert(child);
        Ok(child)
    }

    /// The value of a ref, if it was ever written.
    pub fn read(&self, number: u64) -> Result<Option<&Value>, Error> {
        let holder = self.refs.get(&number).ok_or(Error::Gone)?;
        Ok(holder.value.as_ref())
    }

    /// Make `value` the ref's.
    pub fn write(&mut self, number: u64, value: Value) -> Result<(), Error> {
        let holder = self.refs.get(&number).ok_or(Error::Gone)?;
        let account = holder.account;
        let old = holder.value.as_ref().map_or(0, Value::cost);
        let new = value.cost();
        if new > old {
            self.charge(account, new - old)?;
        } else {
            self.discharge(account, old - new);
        }

        let holder = self.refs.get_mut(&number).ok_or(Error::Gone)?;
        holder.value = Some(value);
        Ok(())
    }

    /// Free the refs of `account` that can't be reached from its root through
    /// refs of its own, and end the accounts it made that can't.
    ///
    /// TODO: in steps, between which others are served: it takes as long as the
    /// account is large.
    pub fn collect(&mut self, account: u64) -> Result<(), Error> {
        self.reach(account)?;

        let mut freed = 0;
        let mut refs = mem::take(&mut self.account_mut(account).refs);
        refs.retain(|number| {
            let holder = self.refs.get_mut(number).expect("store: a ref");
            let is_reached = mem::take(&mut holder.is_reached);
            if !is_reached {
                freed += REF_COST + holder.value.as_ref().map_or(0, Value::cost);
                self.refs.remove(number);
            }
            is_reached
        });
        self.account_mut(account).refs = refs;
        self.discharge(account, freed);

        let mut next = 0;
        while let Some(&child) = self.account_mut(account).children.range(next..).next() {
            next = child + 1;
            if !mem::take(&mut self.account_mut(child).is_reached) {
                self.end(child)?;
            }
        }
        Ok(())
    }

    /// Mark what of `account`'s can be reached from its root.
    fn reach(&mut self, account: u64) -> Result<(), Error> {
        // The refs marked whose values are to be looked through: the last one,
        // which has the one before it.
        let root = self.root(account)?;
        let mut last = Some(root);
        self.ref_mut(root).is_reached = true;

        while let Some(number) = last {
            let holder = self.ref_mut(number);
            last = holder.before.take();
            // Out while others are marked, itself maybe among them.
            let Some(value) = holder.value.take() else {
                continue;
            };
            for link in &value.links {
                match link.to {
                    Object::Ref(to) | Object::ReadOnlyRef(to) => {
                        if let Some(linked) = self.refs.get_mut(&to)
                            && linked.account == account
                            && !mem::replace(&mut linked.is_reached, true)
                        {
                            linked.before = last.replace(to);
                        }
                    }
                    Object::Account(to) | Object::Control(to) => {
                        if let Some(linked) = self.accounts.get_mut(&to)
                            && linked.parent == Some(account)
                        {
                            linked.is_reached = true;
                        }
                    }
                }
            }
            self.ref_mut(number).value = Some(value);
        }
        Ok(())
    }

    /// End `account` and those under it, and free their refs.
    pub fn end(&mut self, account: u64) -> Result<(), Error> {
        let ended = self.account(account)?;
        let parent = ended.parent;
        let parent = parent.expect("store: nobody has the top account's control");
        let used = ended.used;
        self.account_mut(parent).children.remove(&account);
        self.discharge(parent, used + ACCOUNT_COST);

        // Down to one with none under it, which goes, and on from the one above.
        let mut next = account;
        loop {
            let ending = self.account_mut(next);
            if let Some(child) = ending.children.pop_first() {
                next = child;
                continue;
            }

            let above = ending.parent;
            for number in mem::take(&mut ending.refs) {
                self.refs.remove(&number);
            }
            self.accounts.remove(&next);
            match above {
                Some(above) if next != account => next = above,
                _ => return Ok(()),
            }
        }
    }
}
