//! The refs, the storage accounts and the blobs (`blob`), and who pays for what.
//!
//! What an account uses is counted on it and on every account above it, so none
//! of them goes over its limit. What an account itself takes, with its root, is
//! on the account that made it: a new one uses nothing.
//!
//! `collect` and `end` take no memory, so they work when there is none left; for
//! the others, there has to be some (`memory`).
//!
//! There are two top accounts. What is under one is lasting, under the other
//! temporary, which its number says (`object::TEMPORARY`). The two differ only in
//! this: the lasting ones are saved, and none of their values links to anything
//! temporary, whether there is a disk or not.
//!
//! The graph notes which of the lasting refs and accounts changed, for `saved` to
//! write to a disk. How they look there is in `records`.

use alloc::collections::{BTreeMap, BTreeSet};
use core::mem;

use sap_interfaces::store_capnp::{ACCOUNT_COST, REF_COST};
use sap_volume::Changes;

use crate::blob::Blob;
use crate::object::{Object, TEMPORARY, is_temporary};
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
    /// It has to be saved, but the disk fails.
    Unsaved,
    /// A capability to something temporary, in a lasting value.
    Temporary,
    /// More bytes than a blob is to have; not all of them yet; or any, once it is
    /// finished.
    TooMuch,
    Unfinished,
    Finished,
}

pub struct Ref {
    pub account: u64,
    pub value: Option<Value>,
    /// While `collect` runs: whether it found this one, and the one it found
    /// before, if it hasn't looked through that yet.
    is_reached: bool,
    before: Option<u64>,
}

pub struct Account {
    /// The account that made it and pays for it; none for a top one.
    pub parent: Option<u64>,
    pub root: u64,
    /// Its refs, the root among them, its blobs, and the accounts it made.
    refs: BTreeSet<u64>,
    pub blobs: BTreeSet<u64>,
    children: BTreeSet<u64>,
    used: u64,
    /// What it may use; for a part of a top one, only that one's limit counts.
    limit: u64,
    /// Which part of the top one above it this is; 0 for none (`Graph::part`).
    pub part: u16,
    /// As a ref's.
    is_reached: bool,
}

impl Account {
    /// The limit it was made with.
    pub fn own_limit(&self) -> u64 {
        self.limit
    }
}

/// Every ref, account and blob, by number.
pub struct Graph {
    pub refs: BTreeMap<u64, Ref>,
    pub accounts: BTreeMap<u64, Account>,
    pub blobs: BTreeMap<u64, Blob>,
    /// The number of the next of them, and the first that it can't be yet:
    /// a store that starts again on a disk goes on from there, so that no number
    /// is used twice, whatever wasn't saved.
    pub next: u64,
    pub end_of_numbers: u64,
    /// The top account of what is lasting, and of what is temporary, which there is
    /// once somebody asks for it (`make_temporary_top`).
    top: u64,
    temporary_top: Option<u64>,
    /// The accounts that are parts of a top one, by that one's number and theirs.
    parts: BTreeMap<(u64, u16), u64>,
    /// The numbers of the lasting ones that were made, changed or freed since the
    /// last time the graph was saved.
    pub changes: Changes,
}

impl Graph {
    /// With only the lasting top account, which may use `limit` bytes.
    pub fn new(limit: u64) -> Self {
        let mut graph = Graph {
            refs: BTreeMap::new(),
            accounts: BTreeMap::new(),
            blobs: BTreeMap::new(),
            next: 1,
            end_of_numbers: u64::MAX,
            top: 0,
            temporary_top: None,
            parts: BTreeMap::new(),
            changes: Changes::new(),
        };
        graph.top = graph.add_account(None, limit, 0, 0);
        graph
    }

    /// With nothing at all, for what was saved, whose top account is `top`.
    pub fn empty(top: u64, next: u64) -> Self {
        Graph {
            refs: BTreeMap::new(),
            accounts: BTreeMap::new(),
            blobs: BTreeMap::new(),
            next,
            end_of_numbers: next,
            top,
            temporary_top: None,
            parts: BTreeMap::new(),
            changes: Changes::new(),
        }
    }

    /// The top account of what is lasting.
    pub fn top(&self) -> u64 {
        self.top
    }

    /// The top account of what is temporary, if there is one yet.
    pub fn temporary_top(&self) -> Option<u64> {
        self.temporary_top
    }

    /// Make the top account of what is temporary, which may use `limit` bytes. Not at
    /// the start, as a store on a disk has no numbers for it until it has saved.
    pub fn make_temporary_top(&mut self, limit: u64) -> Result<u64, Error> {
        self.check_numbers(2)?;
        let top = self.add_account(None, limit, 0, TEMPORARY);
        self.temporary_top = Some(top);
        Ok(top)
    }

    /// Part `part` of the top account `top`: that itself if it is 0, else an account under
    /// it, which is made the first time.
    pub fn part(&mut self, top: u64, part: u16) -> Result<u64, Error> {
        if part == 0 {
            return Ok(top);
        }
        if let Some(&account) = self.parts.get(&(top, part)) {
            return Ok(account);
        }
        self.check_numbers(2)?;
        self.charge(top, ACCOUNT_COST)?;
        Ok(self.add_account(Some(top), u64::MAX, part, top & TEMPORARY))
    }

    /// The first of `count` numbers in a row for new objects, each with `mark`: none, or
    /// some of `TEMPORARY` and `BLOB`.
    pub fn numbers(&mut self, count: u64, mark: u64) -> u64 {
        let number = self.next;
        self.next += count;
        number | mark
    }

    /// Note that the record `number` was made, changed or freed.
    pub fn note_change(&mut self, number: u64) {
        if !is_temporary(number) {
            self.changes.add(number);
        }
    }

    /// Whether there are `count` numbers left.
    pub fn check_numbers(&self, count: u64) -> Result<(), Error> {
        let are_left = self.end_of_numbers - self.next >= count;
        are_left.then_some(()).ok_or(Error::Unsaved)
    }

    /// Make a new account, with its root, whose numbers have `mark` (`numbers`).
    fn add_account(&mut self, parent: Option<u64>, limit: u64, part: u16, mark: u64) -> u64 {
        let account = self.numbers(1, mark);
        let root = self.numbers(1, mark);
        self.put_account(account, parent, root, limit, part);
        self.put_ref(root, account, None);
        self.note_change(account);
        self.note_change(root);
        account
    }

    /// Have the account `number`, without its root, and with nothing in it.
    pub fn put_account(
        &mut self,
        number: u64,
        parent: Option<u64>,
        root: u64,
        limit: u64,
        part: u16,
    ) {
        let account = Account {
            parent,
            root,
            refs: BTreeSet::new(),
            blobs: BTreeSet::new(),
            children: BTreeSet::new(),
            used: 0,
            limit,
            part,
            is_reached: false,
        };
        self.accounts.insert(number, account);
        if let Some(parent) = parent {
            self.account_mut(parent).children.insert(number);
            if part != 0 {
                self.parts.insert((parent, part), number);
            }
        }
    }

    /// Have the ref `number`, of `account`'s, which is there.
    pub fn put_ref(&mut self, number: u64, account: u64, value: Option<Value>) {
        let holder = Ref {
            account,
            value,
            is_reached: false,
            before: None,
        };
        self.refs.insert(number, holder);
        self.account_mut(account).refs.insert(number);
    }

    /// An account that is there, as those are that a ref or an account names.
    pub fn account_mut(&mut self, account: u64) -> &mut Account {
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
            Object::Blob(number) | Object::BlobWriter(number) => self.blobs.contains_key(&number),
        }
    }

    /// Count `bytes` more on `account` and those above it, if all of them may
    /// use that.
    pub fn charge(&mut self, account: u64, bytes: u64) -> Result<(), Error> {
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
    pub fn discharge(&mut self, account: u64, bytes: u64) {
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
        Ok((self.account(account)?.used, self.limit(account)?))
    }

    /// How much `account` may use at most.
    pub fn limit(&self, account: u64) -> Result<u64, Error> {
        let account = self.account(account)?;
        match account.parent {
            Some(top) if account.part != 0 => Ok(self.account(top)?.limit),
            _ => Ok(account.limit),
        }
    }

    /// Have the top account `top` use `limit` bytes at most.
    pub fn set_limit(&mut self, top: u64, limit: u64) {
        self.account_mut(top).limit = limit;
    }

    /// Whether the top account `top` has a part `part` already.
    pub fn has_part(&self, top: u64, part: u16) -> bool {
        self.parts.contains_key(&(top, part))
    }

    /// A new ref of `account`'s, temporary if that is.
    pub fn create(&mut self, account: u64) -> Result<u64, Error> {
        self.check_numbers(1)?;
        self.charge(account, REF_COST)?;
        let number = self.numbers(1, account & TEMPORARY);
        self.put_ref(number, account, None);
        self.note_change(number);
        Ok(number)
    }

    /// A new account under `parent`, temporary if that is, which may use `limit`
    /// bytes.
    pub fn child(&mut self, parent: u64, limit: u64) -> Result<u64, Error> {
        if limit > self.limit(parent)? {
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

        self.check_numbers(2)?;
        self.charge(parent, ACCOUNT_COST)?;
        Ok(self.add_account(Some(parent), limit, 0, parent & TEMPORARY))
    }

    /// The value of a ref, if it was ever written.
    pub fn read(&self, number: u64) -> Result<Option<&Value>, Error> {
        let holder = self.refs.get(&number).ok_or(Error::Gone)?;
        Ok(holder.value.as_ref())
    }

    /// Make `value` the ref's.
    pub fn write(&mut self, number: u64, value: Value) -> Result<(), Error> {
        let holder = self.refs.get(&number).ok_or(Error::Gone)?;
        let mut links = value.links.iter();
        if !is_temporary(number) && links.any(|link| link.to.is_temporary()) {
            return Err(Error::Temporary);
        }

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
        self.note_change(number);
        Ok(())
    }

    /// Free the refs and blobs of `account` that can't be reached from its root through
    /// refs of its own, and end the accounts it made that can't. The parts of a top one
    /// stay: whoever has those isn't told of by its root.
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
                self.note_change(*number);
            }
            is_reached
        });
        self.account_mut(account).refs = refs;

        let mut blobs = mem::take(&mut self.account_mut(account).blobs);
        blobs.retain(|&number| {
            let blob = self.blobs.get_mut(&number).expect("store: a blob");
            let is_reached = mem::take(&mut blob.is_reached);
            if !is_reached {
                freed += self.remove_blob(number);
            }
            is_reached
        });
        self.account_mut(account).blobs = blobs;
        self.discharge(account, freed);

        let mut next = 0;
        while let Some(&child) = self.account_mut(account).children.range(next..).next() {
            next = child + 1;
            let account = self.account_mut(child);
            let is_reached = mem::take(&mut account.is_reached);
            if !is_reached && account.part == 0 {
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
                    Object::Blob(to) => {
                        if let Some(linked) = self.blobs.get_mut(&to)
                            && linked.account == account
                        {
                            linked.is_reached = true;
                        }
                    }
                    // Never in a value.
                    Object::BlobWriter(_) => (),
                }
            }
            self.ref_mut(number).value = Some(value);
        }
        Ok(())
    }

    /// End `account` and those under it, and free their refs and blobs.
    pub fn end(&mut self, account: u64) -> Result<(), Error> {
        let ended = self.account(account)?;
        let parent = ended.parent;
        let parent = parent.expect("store: nobody has a top account's control");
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
            let blobs = mem::take(&mut ending.blobs);
            for number in mem::take(&mut ending.refs) {
                self.refs.remove(&number);
                self.note_change(number);
            }
            for number in blobs {
                self.remove_blob(number);
            }
            self.accounts.remove(&next);
            self.note_change(next);
            match above {
                Some(above) if next != account => next = above,
                _ => return Ok(()),
            }
        }
    }
}
