//! The launch entries, in the launcher's storage account: each in a ref of its
//! own, which has the capability to the one before it, and the last one in the
//! account's root (`launcher.capnp`). Nothing of them is kept in memory.
//!
//! Each change is one write, so a launcher that ends halfway leaves the entries
//! as they were before or after. What else it left is then freed by the next
//! `collect`, one of which is the first thing a launcher does.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::rpc::{ref_, storage_account, storage_control};
use sap_interfaces::store_capnp::ref_::write_params;
use sap_process::process_slot;
use sap_rpc::{Capabilities, Error, Exception, Give, Gives, Kind, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};

use crate::components::launcher_capnp::{entry, launcher_state};

/// The ids of the types of its values. They only tell whoever looks what a ref
/// has.
/// TODO: from the schema, once the generated code has them.
const STATE_TYPE: u64 = 1;
const ENTRY_TYPE: u64 = 2;

/// The most capabilities an answer of the store's brings.
const MAX_ARRIVING: usize = 2;

/// Memory for the messages of one call.
type Words = [u64; MAX_MESSAGE_LENGTH];

const fn words() -> Words {
    [0; MAX_MESSAGE_LENGTH]
}

pub struct Entries {
    /// Where capabilities arrive.
    window: Window,
    account: usize,
    /// The account that programs' temporary ones are made with.
    temporary: usize,
    root: OwnedSlot,
}

/// An entry, as read from the store.
pub struct Entry {
    pub name: String,
    pub program: String,
    /// Its program's state.
    pub account: OwnedSlot,
    /// How much it may store for the time of a run.
    pub temporary: u64,
    /// Its program's settings; empty for none.
    pub settings: Vec<u8>,
    /// Its program is to run until it ends, also after the launcher did.
    pub is_started: bool,
    /// The ref of the entry before it.
    before: Option<OwnedSlot>,
}

/// What a new entry is to be.
pub struct New<'a> {
    pub name: &'a str,
    pub program: &'a str,
    /// How many bytes its program may store, and for the time of a run.
    pub storage: u64,
    pub temporary: u64,
    pub settings: &'a [u8],
}

/// An entry where it is stored: its ref, what is in it, and the hash of that value.
struct Placed {
    holder: OwnedSlot,
    entry: Entry,
    hash: Hash,
}

/// A temporary account for one run of a program.
pub struct Temporary {
    pub account: OwnedSlot,
    /// What ends it.
    control: OwnedSlot,
}

/// The hash of a value; `None` for a ref without one.
type Hash = Option<[u8; 32]>;

/// What to answer when a call on the store failed: what the store said, if it
/// did.
fn failed(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        _ => Exception::new(Kind::Disconnected, "the store doesn't answer"),
    }
}

fn unreadable(_: capnp::Error) -> Exception {
    Exception::failed("the launcher's state can't be read")
}

/// The capability that arrived in a slot, if one did, in one of its own.
fn keep(arrived: Option<usize>) -> Result<OwnedSlot, Exception> {
    arrived
        .and_then(OwnedSlot::take)
        .ok_or_else(|| Exception::failed("a capability of the launcher's state is gone"))
}

impl Entries {
    /// Those in the storage account in slot `account`. The one in slot `temporary` is
    /// for the time programs run.
    pub fn open(account: usize, temporary: usize) -> Result<Self, Exception> {
        let window = Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_ARRIVING).expect("launcher: slots"),
            count: MAX_ARRIVING,
        };
        let object = |capability| Object { capability, window };
        let mut client = storage_account::Client(object(account));
        client.collect(&mut words(), |_, _| ()).map_err(failed)?;
        let mut scratch = storage_account::Client(object(temporary));
        scratch.collect(&mut words(), |_, _| ()).map_err(failed)?;

        let mut words = words();
        let reply = client.root(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let root = keep(results.ref_slot(&reply.capabilities()))?;
        Ok(Entries {
            window,
            account,
            temporary,
            root,
        })
    }

    fn object(&self, capability: usize) -> Object {
        Object {
            capability,
            window: self.window,
        }
    }

    /// The ref of the last entry, if there is any, and the hash of the root.
    fn last(&self) -> Result<(Option<OwnedSlot>, Hash), Exception> {
        let mut words = words();
        let mut root = ref_::Client(self.object(self.root.number()));
        let reply = root.read(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let state = results.get_value().get_as::<launcher_state::Reader>();
        let state = state.map_err(unreadable)?;
        let last = state.last_slot(&reply.capabilities());
        let hash = results.get_hash()?.try_into().ok();
        Ok((last.map(|last| keep(Some(last))).transpose()?, hash))
    }

    /// The entry in `holder`, and the hash of its value.
    fn read(&self, holder: &OwnedSlot) -> Result<(Entry, Hash), Exception> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.number()));
        let reply = holder.read(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let entry = results.get_value().get_as::<entry::Reader>();
        let entry = entry.map_err(unreadable)?;
        let hash = results.get_hash()?.try_into().ok();
        Ok((Entry::from_message(entry, &reply.capabilities())?, hash))
    }

    /// Replace the value of `holder`, which has the hash `expected`, with what
    /// `build` writes.
    fn write(
        &self,
        holder: usize,
        expected: Hash,
        build: impl FnOnce(write_params::Builder<'_>, &mut Gives),
    ) -> Result<(), Exception> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder));
        let written = holder.write(&mut words, |mut params, gives| {
            if let Some(hash) = &expected {
                params.set_expected(hash);
            }
            build(params, gives);
        });
        let written = written.map_err(failed)?;
        if !written.get().map_err(failed)?.get_written() {
            return Err(Exception::failed(
                "someone else writes the launcher's state",
            ));
        }
        Ok(())
    }

    /// Make `last` the last entry; `hash` is the root's.
    fn set_last(&self, last: Option<&OwnedSlot>, hash: Hash) -> Result<(), Exception> {
        self.write(self.root.number(), hash, |mut params, gives| {
            params.set_type(STATE_TYPE);
            let mut state = params.init_value().init_as::<launcher_state::Builder>();
            if let Some(last) = last {
                state.give_last(gives, Give::copy(last.number()));
            }
        })
    }

    fn write_entry(&self, holder: usize, hash: Hash, entry: &Entry) -> Result<(), Exception> {
        self.write(holder, hash, |mut params, gives| {
            params.set_type(ENTRY_TYPE);
            entry.write(params.init_value().init_as(), gives);
        })
    }

    /// The entry `name`.
    pub fn find(&self, name: &str) -> Result<Entry, Exception> {
        Ok(self.locate(name)?.0.entry)
    }

    /// As `search`, where there has to be one.
    fn locate(&self, name: &str) -> Result<(Placed, Option<Placed>), Exception> {
        let found = self.search(name)?;
        found.ok_or_else(|| Exception::failed("no entry with this name"))
    }

    /// The entry `name`, if there is one, and the one after it, if that isn't the root,
    /// without its capability to the first.
    fn search(&self, name: &str) -> Result<Option<(Placed, Option<Placed>)>, Exception> {
        let mut after = None;
        let (mut next, _) = self.last()?;
        while let Some(holder) = next {
            let (entry, hash) = self.read(&holder)?;
            let mut placed = Placed {
                holder,
                entry,
                hash,
            };
            if placed.entry.name == name {
                return Ok(Some((placed, after)));
            }
            next = placed.entry.before.take();
            after = Some(placed);
        }
        Ok(None)
    }

    /// Give `each` the entries before the one named `after`, or all if that is empty, the
    /// last first, until it returns false: whether it had them all.
    pub fn list(
        &self,
        after: &str,
        mut each: impl FnMut(&Entry) -> bool,
    ) -> Result<bool, Exception> {
        let mut next = match after {
            "" => self.last()?.0,
            after => self.find(after)?.before,
        };
        while let Some(holder) = next {
            let (entry, _) = self.read(&holder)?;
            if !each(&entry) {
                return Ok(false);
            }
            next = entry.before;
        }
        Ok(true)
    }

    /// Note whether the program of the entry `name` is to run until it ends.
    pub fn set_started(&self, name: &str, is_started: bool) -> Result<(), Exception> {
        let (mut placed, _) = self.locate(name)?;
        if placed.entry.is_started == is_started {
            return Ok(());
        }
        placed.entry.is_started = is_started;
        self.write_entry(placed.holder.number(), placed.hash, &placed.entry)
    }

    /// Add an entry. Its program isn't to run yet.
    pub fn add(&self, new: &New) -> Result<(), Exception> {
        if self.search(new.name)?.is_some() {
            return Err(Exception::failed("an entry with this name exists"));
        }
        let added = self.link_new(new);
        if added.is_err() {
            // What it made before it failed.
            self.collect_own()?;
        }
        added
    }

    fn link_new(&self, new: &New) -> Result<(), Exception> {
        let mut client = storage_account::Client(self.object(self.account));
        let mut words = words();
        let reply = client.create(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let holder = keep(results.ref_slot(&reply.capabilities()))?;
        drop(reply);

        // Without its control: it ends when nothing leads to it and the launcher's own
        // account is collected.
        let (account, _) = self.child(self.account, new.storage)?;
        let (before, hash) = self.last()?;
        let entry = Entry {
            name: new.name.into(),
            program: new.program.into(),
            account,
            temporary: new.temporary,
            settings: new.settings.into(),
            is_started: false,
            before,
        };
        self.write_entry(holder.number(), None, &entry)?;
        self.set_last(Some(&holder), hash)
    }

    /// A new account under `account`, which may use `limit` bytes, and its control.
    fn child(&self, account: usize, limit: u64) -> Result<(OwnedSlot, OwnedSlot), Exception> {
        let mut client = storage_account::Client(self.object(account));
        let mut words = words();
        let reply = client.child(&mut words, |mut params, _| params.set_limit(limit));
        let reply = reply.map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let capabilities = reply.capabilities();
        let account = keep(results.account_slot(&capabilities))?;
        Ok((account, keep(results.control_slot(&capabilities))?))
    }

    /// A temporary account for a run of `entry`'s program.
    pub fn temporary_for(&self, entry: &Entry) -> Result<Temporary, Exception> {
        let (account, control) = self.child(self.temporary, entry.temporary)?;
        Ok(Temporary { account, control })
    }

    /// End the account of a run that is over.
    pub fn end(&self, temporary: Temporary) -> Result<(), Exception> {
        let mut control = storage_control::Client(self.object(temporary.control.number()));
        let mut words = words();
        control.end(&mut words, |_, _| ()).map(drop).map_err(failed)
    }

    /// Remove the entry `name`, with all that its program stored.
    pub fn remove(&self, name: &str) -> Result<(), Exception> {
        let (removed, after) = self.locate(name)?;
        let removed = removed.entry;
        match after {
            None => {
                let (_, hash) = self.last()?;
                self.set_last(removed.before.as_ref(), hash)?;
            }
            Some(mut after) => {
                after.entry.before = removed.before;
                self.write_entry(after.holder.number(), after.hash, &after.entry)?;
            }
        }
        // Nothing leads to its ref and its account any more.
        self.collect_own()
    }

    /// Free what the launcher made that is in no entry.
    fn collect_own(&self) -> Result<(), Exception> {
        self.collect_account(self.account)
    }

    /// Free what the program of `entry`, which has ended, made and didn't keep.
    pub fn collect(&self, entry: &Entry) -> Result<(), Exception> {
        self.collect_account(entry.account.number())
    }

    fn collect_account(&self, account: usize) -> Result<(), Exception> {
        let mut account = storage_account::Client(self.object(account));
        let mut words = words();
        let collected = account.collect(&mut words, |_, _| ());
        collected.map(drop).map_err(failed)
    }

    /// Have the store save everything, what the programs wrote too.
    pub fn save(&self) -> Result<(), Exception> {
        let mut account = storage_account::Client(self.object(self.account));
        let mut words = words();
        let saved = account.save(&mut words, |_, _| ());
        saved.map(drop).map_err(failed)
    }

    /// What the program of `entry` stores, and its limit.
    pub fn usage(&self, entry: &Entry) -> Result<(u64, u64), Exception> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(entry.account.number()));
        let reply = account.usage(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        Ok((results.get_used(), results.get_limit()))
    }
}

impl Entry {
    fn from_message(entry: entry::Reader, arrived: &Capabilities) -> Result<Self, Exception> {
        let before = entry.before_slot(arrived);
        Ok(Entry {
            name: entry.get_name()?.to_str()?.into(),
            program: entry.get_program()?.to_str()?.into(),
            account: keep(entry.account_slot(arrived))?,
            temporary: entry.get_temporary(),
            settings: entry.get_settings()?.into(),
            is_started: entry.get_is_started(),
            before: before.map(|before| keep(Some(before))).transpose()?,
        })
    }

    fn write(&self, mut entry: entry::Builder, gives: &mut Gives) {
        entry.set_name(&self.name);
        entry.set_program(&self.program);
        entry.set_temporary(self.temporary);
        entry.set_is_started(self.is_started);
        if !self.settings.is_empty() {
            entry.set_settings(&self.settings);
        }
        entry.give_account(gives, Give::copy(self.account.number()));
        if let Some(before) = &self.before {
            entry.give_before(gives, Give::copy(before.number()));
        }
    }
}
