//! The two lists that the launcher keeps in its storage account, of entries and of
//! installed programs (`launcher.capnp`): each thing is in a ref of its own, which has the
//! capability to the one before it, and the last ones are in the account's root. Nothing of
//! them is kept in memory.
//!
//! Each change is one write, so a launcher that ends halfway leaves the lists as they were
//! before or after. What else it left is then freed by the next `collect`, one of which is
//! the first thing a launcher does.

use core::marker::PhantomData;

use sap_rpc::{Capabilities, Exception, Give, Gives};
use sap_rt::slots::OwnedSlot;

use crate::components::launcher_capnp::launcher_state;
use crate::storage::{Hash, Storage, keep, unreadable};

/// The id of the type of the root's value, as `Item::TYPE`.
const STATE_TYPE: u64 = 1;

/// What a list is of.
pub trait Item: Sized {
    /// The id of its type in the store. It only tells whoever looks what a ref has.
    /// TODO: from the schema, once the generated code has them.
    const TYPE: u64;

    /// Where the root has the last one.
    fn last(state: &mut State) -> &mut Option<OwnedSlot>;

    /// The ref of the one before it.
    fn before(&mut self) -> &mut Option<OwnedSlot>;

    fn read(value: capnp::any_pointer::Reader, arrived: &Capabilities) -> Result<Self, Exception>;

    fn write(&self, value: capnp::any_pointer::Builder, gives: &mut Gives);
}

/// What the root of the launcher's account has (`LauncherState`).
pub struct State {
    pub last_entry: Option<OwnedSlot>,
    pub last_program: Option<OwnedSlot>,
}

/// One where it is stored: its ref, what is in it, and the hash of that value.
pub struct Placed<T> {
    pub item: T,
    holder: OwnedSlot,
    hash: Hash,
}

/// What `List::search` finds.
pub struct Found<T> {
    pub placed: Placed<T>,
    /// The one after it, if it isn't the last, without its capability to it.
    after: Option<Placed<T>>,
}

pub struct List<T> {
    root: OwnedSlot,
    of: PhantomData<T>,
}

/// The capability that arrived in a slot, if one did, in one of its own.
pub fn keep_if_any(arrived: Option<usize>) -> Result<Option<OwnedSlot>, Exception> {
    arrived.map(|arrived| keep(Some(arrived))).transpose()
}

impl<T: Item> List<T> {
    /// The one in the launcher's account.
    pub fn open(storage: &Storage) -> Result<Self, Exception> {
        Ok(List {
            root: storage.root(storage.own())?,
            of: PhantomData,
        })
    }

    fn state(&self, storage: &Storage) -> Result<(State, Hash), Exception> {
        storage.read(&self.root, |value, arrived| {
            let state = value.get_as::<launcher_state::Reader>();
            let state = state.map_err(unreadable)?;
            Ok(State {
                last_entry: keep_if_any(state.last_entry_slot(arrived))?,
                last_program: keep_if_any(state.last_program_slot(arrived))?,
            })
        })
    }

    /// Make `last` the last one.
    fn set_last(&self, storage: &Storage, last: Option<OwnedSlot>) -> Result<(), Exception> {
        let (mut state, hash) = self.state(storage)?;
        *T::last(&mut state) = last;
        storage.write(&self.root, hash, STATE_TYPE, |value, gives| {
            let mut written = value.init_as::<launcher_state::Builder>();
            if let Some(last) = &state.last_entry {
                let last = Give::copy(last.number());
                written.reborrow().give_last_entry(gives, last);
            }
            if let Some(last) = &state.last_program {
                written.give_last_program(gives, Give::copy(last.number()));
            }
        })
    }

    /// The ref of the last one, if there is any.
    fn last(&self, storage: &Storage) -> Result<Option<OwnedSlot>, Exception> {
        let (mut state, _) = self.state(storage)?;
        Ok(T::last(&mut state).take())
    }

    /// The one that `is_it`, if there is one.
    pub fn search(
        &self,
        storage: &Storage,
        is_it: impl Fn(&T) -> bool,
    ) -> Result<Option<Found<T>>, Exception> {
        let mut after = None;
        let mut next = self.last(storage)?;
        while let Some(holder) = next {
            let (item, hash) = storage.read(&holder, T::read)?;
            let mut placed = Placed { item, holder, hash };
            if is_it(&placed.item) {
                return Ok(Some(Found { placed, after }));
            }
            next = placed.item.before().take();
            after = Some(placed);
        }
        Ok(None)
    }

    /// Give `each` those before `after`, or all without it, the last first, until it
    /// returns false: whether it had them all.
    pub fn list(
        &self,
        storage: &Storage,
        after: Option<Placed<T>>,
        mut each: impl FnMut(&T) -> bool,
    ) -> Result<bool, Exception> {
        let mut next = match after {
            None => self.last(storage)?,
            Some(mut after) => after.item.before().take(),
        };
        while let Some(holder) = next {
            let (mut item, _) = storage.read(&holder, T::read)?;
            if !each(&item) {
                return Ok(false);
            }
            next = item.before().take();
        }
        Ok(true)
    }

    /// Add `item` as the last one.
    pub fn add(&self, storage: &Storage, mut item: T) -> Result<(), Exception> {
        let holder = storage.create()?;
        *item.before() = self.last(storage)?;
        storage.write(&holder, None, T::TYPE, |value, gives| {
            item.write(value, gives);
        })?;
        self.set_last(storage, Some(holder))
    }

    /// Store what was changed in `placed`.
    pub fn update(&self, storage: &Storage, placed: &Placed<T>) -> Result<(), Exception> {
        storage.write(&placed.holder, placed.hash, T::TYPE, |value, gives| {
            placed.item.write(value, gives);
        })
    }

    /// Remove the one that was `found`. Nothing leads to it then, and the next `collect`
    /// frees it.
    pub fn remove(&self, storage: &Storage, found: Found<T>) -> Result<(), Exception> {
        let Found { mut placed, after } = found;
        let before = placed.item.before().take();
        match after {
            None => self.set_last(storage, before),
            Some(mut after) => {
                *after.item.before() = before;
                self.update(storage, &after)
            }
        }
    }
}
