//! The launch entries (`interfaces/system/launcher.capnp`): each a program with its state,
//! in one of the launcher's lists (`list`).

use alloc::string::String;
use alloc::vec::Vec;

use sap_rpc::{Capabilities, Exception, Give, Gives, MAX_CAPABILITIES};
use sap_rt::slots::OwnedSlot;

use crate::components::launcher_capnp::entry;
use crate::installed::{Installed, ProgramHash, program_hash};
use crate::list::{Found, Item, List, State, keep_if_any};
use crate::storage::{Made, Storage, keep, unreadable};

pub struct Entries {
    list: List<Entry>,
    /// The account that programs' temporary ones are made with.
    temporary: usize,
}

/// An entry, as read from the store.
pub struct Entry {
    pub name: String,
    /// Its program's name.
    pub program: String,
    /// That program, if it doesn't come with the boot image.
    pub installed: Option<EntryProgram>,
    /// The installed programs that serve it.
    pub uses: Vec<EntryProgram>,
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

/// An installed program of an entry's, which has it as long as the entry is there.
pub struct EntryProgram {
    pub hash: ProgramHash,
    /// The program's own account.
    pub account: OwnedSlot,
}

/// What a new entry is to be.
pub struct New<'a> {
    pub name: &'a str,
    pub program: NewProgram<'a>,
    /// The installed programs that serve it.
    pub uses: Vec<Installed>,
    /// How many bytes its program may store, and for the time of a run.
    pub storage: u64,
    pub temporary: u64,
    pub settings: &'a [u8],
}

/// Which program a new entry is for.
pub enum NewProgram<'a> {
    /// The boot image's with this name.
    Boot(&'a str),
    Installed(Installed),
}

impl From<Installed> for EntryProgram {
    fn from(program: Installed) -> Self {
        EntryProgram {
            hash: program.hash,
            account: program.account,
        }
    }
}

/// How many programs an entry can use: an entry's value has the capabilities to them, its
/// own program, its state and the entry before it, and a run's composition is passed as
/// many.
///
/// TODO: more, in values of their own, once a program needs them.
const MAX_USES: usize = MAX_CAPABILITIES - 3;

/// Whether what `new` uses can go with its program: the resolver knows them all by name.
fn check_uses(new: &New) -> Result<(), Exception> {
    if new.uses.len() > MAX_USES {
        return Err(Exception::failed("more programs than an entry can use"));
    }
    let own = match &new.program {
        NewProgram::Boot(name) => name,
        NewProgram::Installed(program) => program.name.as_str(),
    };
    let mut names: Vec<&str> = new.uses.iter().map(|used| used.name.as_str()).collect();
    names.push(own);
    names.sort_unstable();
    match names.windows(2).any(|pair| pair[0] == pair[1]) {
        true => Err(Exception::failed("two programs with the same name")),
        false => Ok(()),
    }
}

impl Item for Entry {
    const TYPE: u64 = 2;

    fn last(state: &mut State) -> &mut Option<OwnedSlot> {
        &mut state.last_entry
    }

    fn before(&mut self) -> &mut Option<OwnedSlot> {
        &mut self.before
    }

    fn read(value: capnp::any_pointer::Reader, arrived: &Capabilities) -> Result<Self, Exception> {
        let entry = value.get_as::<entry::Reader>().map_err(unreadable)?;
        let hash = entry.get_program_hash()?.try_into();
        let installed = keep_if_any(entry.installed_slot(arrived))?;
        let installed = hash.ok().zip(installed);
        let uses = entry.get_uses()?.iter().map(|used| {
            Ok(EntryProgram {
                hash: program_hash(used.get_hash())?,
                account: keep(used.account_slot(arrived))?,
            })
        });
        let uses = uses.collect::<Result<_, Exception>>()?;
        Ok(Entry {
            name: entry.get_name()?.to_str()?.into(),
            program: entry.get_program()?.to_str()?.into(),
            installed: installed.map(|(hash, account)| EntryProgram { hash, account }),
            uses,
            account: keep(entry.account_slot(arrived))?,
            temporary: entry.get_temporary(),
            settings: entry.get_settings()?.into(),
            is_started: entry.get_is_started(),
            before: keep_if_any(entry.before_slot(arrived))?,
        })
    }

    fn write(&self, value: capnp::any_pointer::Builder, gives: &mut Gives) {
        let mut entry = value.init_as::<entry::Builder>();
        entry.set_name(&self.name);
        entry.set_program(&self.program);
        entry.set_temporary(self.temporary);
        entry.set_is_started(self.is_started);
        if !self.settings.is_empty() {
            entry.set_settings(&self.settings);
        }
        let account = Give::copy(self.account.number());
        entry.reborrow().give_account(gives, account);
        if let Some(program) = &self.installed {
            entry.set_program_hash(&program.hash);
            let account = Give::copy(program.account.number());
            entry.reborrow().give_installed(gives, account);
        }
        if !self.uses.is_empty() {
            let mut uses = entry.reborrow().init_uses(self.uses.len() as u32);
            for (i, program) in self.uses.iter().enumerate() {
                let mut used = uses.reborrow().get(i as u32);
                used.set_hash(&program.hash);
                used.give_account(gives, Give::copy(program.account.number()));
            }
        }
        if let Some(before) = &self.before {
            entry.give_before(gives, Give::copy(before.number()));
        }
    }
}

impl Entries {
    /// Those in the launcher's account. The one in slot `temporary` is for the time
    /// programs run.
    pub fn open(storage: &Storage, temporary: usize) -> Result<Self, Exception> {
        storage.collect(temporary)?;
        Ok(Entries {
            list: List::open(storage)?,
            temporary,
        })
    }

    /// The entry `name`.
    pub fn find(&self, storage: &Storage, name: &str) -> Result<Entry, Exception> {
        Ok(self.locate(storage, name)?.placed.item)
    }

    /// The entry `name`, where it is.
    fn locate(&self, storage: &Storage, name: &str) -> Result<Found<Entry>, Exception> {
        let found = self.list.search(storage, |entry| entry.name == name)?;
        found.ok_or_else(|| Exception::failed("no entry with this name"))
    }

    /// Give `each` the entries before the one named `after`, or all if that is empty, the
    /// last first, until it returns false: whether it had them all.
    pub fn list(
        &self,
        storage: &Storage,
        after: &str,
        each: impl FnMut(&Entry) -> bool,
    ) -> Result<bool, Exception> {
        let after = match after {
            "" => None,
            after => Some(self.locate(storage, after)?.placed),
        };
        self.list.list(storage, after, each)
    }

    /// Note whether the program of the entry `name` is to run until it ends.
    pub fn set_started(
        &self,
        storage: &Storage,
        name: &str,
        is_started: bool,
    ) -> Result<(), Exception> {
        let mut placed = self.locate(storage, name)?.placed;
        if placed.item.is_started == is_started {
            return Ok(());
        }
        placed.item.is_started = is_started;
        self.list.update(storage, &placed)
    }

    /// Add an entry. Its program isn't to run yet.
    pub fn add(&self, storage: &Storage, new: New) -> Result<(), Exception> {
        let same = self.list.search(storage, |entry| entry.name == new.name)?;
        if same.is_some() {
            return Err(Exception::failed("an entry with this name exists"));
        }
        let added = self.add_new(storage, new);
        if added.is_err() {
            // What it made before it failed.
            storage.collect(storage.own())?;
        }
        added
    }

    fn add_new(&self, storage: &Storage, new: New) -> Result<(), Exception> {
        check_uses(&new)?;
        let (program, installed) = match new.program {
            NewProgram::Boot(name) => (name.into(), None),
            NewProgram::Installed(program) => (program.name.clone(), Some(program.into())),
        };
        // Without its control: it ends when nothing leads to it and the launcher's own
        // account is collected.
        let state = storage.child(storage.own(), new.storage)?;
        let entry = Entry {
            name: new.name.into(),
            program,
            installed,
            uses: new.uses.into_iter().map(EntryProgram::from).collect(),
            account: state.account,
            temporary: new.temporary,
            settings: new.settings.into(),
            is_started: false,
            before: None,
        };
        self.list.add(storage, entry)
    }

    /// Remove the entry `name`, with all that its program stored, and the program if
    /// nothing else has it.
    pub fn remove(&self, storage: &Storage, name: &str) -> Result<(), Exception> {
        let found = self.locate(storage, name)?;
        self.list.remove(storage, found)?;
        storage.collect(storage.own())
    }

    /// A temporary account for a run of `entry`'s program.
    pub fn temporary_for(&self, storage: &Storage, entry: &Entry) -> Result<Made, Exception> {
        storage.child(self.temporary, entry.temporary)
    }
}
