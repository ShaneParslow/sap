//! The programs that are installed (`Launcher.install` in
//! `interfaces/system/launcher.capnp`), in one of the launcher's lists (`list`).
//!
//! Each has a storage account of its own, for its manifest and image, that the list and
//! the entries for the program have capabilities to. So it is there from the moment that
//! somebody installs it, who writes the image to the store and not to the launcher; and it
//! goes when neither the list nor an entry has it any more.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::component_capnp::manifest;
use sap_interfaces::store_capnp::BLOB_COST;
use sap_rpc::{Capabilities, Exception, Give, Gives};
use sap_rt::slots::OwnedSlot;

use crate::components::launcher_capnp::{contents, installed_program};
use crate::list::{Item, List, State, keep_if_any};
use crate::read_message;
use crate::storage::{Storage, keep, unreadable};

/// The BLAKE3 hash of a program's manifest, which names the program.
pub type ProgramHash = [u8; 32];

/// The id of the type of `Contents`, as `Item::TYPE`.
const CONTENTS_TYPE: u64 = 4;

/// What a program's account may use besides its image: more than a manifest can be long.
const MANIFEST_STORAGE: u64 = 16 * 1024;

pub struct InstalledPrograms {
    list: List<Installed>,
    /// What writes the images that aren't complete yet, by the programs' hashes.
    writers: Vec<(ProgramHash, OwnedSlot)>,
}

/// An installed program, or one that is being installed, as read from the store.
pub struct Installed {
    pub hash: ProgramHash,
    pub name: String,
    pub account: OwnedSlot,
    before: Option<OwnedSlot>,
}

/// What a program is.
pub struct Contents {
    pub manifest: Vec<u8>,
    /// Its image, a `Blob`; none until it is complete.
    pub image: Option<OwnedSlot>,
}

impl Item for Installed {
    const TYPE: u64 = 3;

    fn last(state: &mut State) -> &mut Option<OwnedSlot> {
        &mut state.last_program
    }

    fn before(&mut self) -> &mut Option<OwnedSlot> {
        &mut self.before
    }

    fn read(value: capnp::any_pointer::Reader, arrived: &Capabilities) -> Result<Self, Exception> {
        let program = value.get_as::<installed_program::Reader>();
        let program = program.map_err(unreadable)?;
        Ok(Installed {
            hash: program_hash(program.get_hash())?,
            name: program.get_name()?.to_str()?.into(),
            account: keep(program.account_slot(arrived))?,
            before: keep_if_any(program.before_slot(arrived))?,
        })
    }

    fn write(&self, value: capnp::any_pointer::Builder, gives: &mut Gives) {
        let mut program = value.init_as::<installed_program::Builder>();
        program.set_hash(&self.hash);
        program.set_name(&self.name);
        let account = Give::copy(self.account.number());
        program.reborrow().give_account(gives, account);
        if let Some(before) = &self.before {
            program.give_before(gives, Give::copy(before.number()));
        }
    }
}

/// The hash of a program in a message.
pub fn program_hash(data: capnp::Result<&[u8]>) -> Result<ProgramHash, Exception> {
    let hash = data?.try_into();
    hash.map_err(|_| Exception::failed("a program's hash has 32 bytes"))
}

/// The name in `manifest`, and the hash of the image. Fails if it isn't a manifest.
fn declared(manifest: &[u8]) -> Result<(String, [u8; 32]), Exception> {
    read_message(manifest, |message| {
        let manifest = message.get_root::<manifest::Reader>()?;
        let name = crate::name(manifest.get_name())?;
        let image = manifest.get_image_hash()?.try_into();
        let image = image.map_err(|_| Exception::failed("a manifest without an image"))?;
        Ok((name.into(), image))
    })
}

impl Contents {
    /// What there is in the program's account in slot `account`.
    pub fn read(storage: &Storage, account: usize) -> Result<Contents, Exception> {
        let root = storage.root(account)?;
        let (contents, _) = storage.read(&root, |value, arrived| {
            let contents = value.get_as::<contents::Reader>().map_err(unreadable)?;
            Ok(Contents {
                manifest: contents.get_manifest()?.into(),
                image: keep_if_any(contents.image_slot(arrived))?,
            })
        })?;
        Ok(contents)
    }

    /// Have the program's account in slot `account` have this, in place of what it had.
    fn write(&self, storage: &Storage, account: usize) -> Result<(), Exception> {
        let root = storage.root(account)?;
        let ((), hash) = storage.read(&root, |_, _| Ok(()))?;
        storage.write(&root, hash, CONTENTS_TYPE, |value, gives| {
            let mut contents = value.init_as::<contents::Builder>();
            contents.set_manifest(&self.manifest);
            if let Some(image) = &self.image {
                contents.give_image(gives, Give::copy(image.number()));
            }
        })
    }
}

impl InstalledPrograms {
    /// Those in the launcher's account. The ones that weren't complete when the last
    /// launcher ended are none.
    pub fn open(storage: &Storage) -> Result<Self, Exception> {
        let mut programs = InstalledPrograms {
            list: List::open(storage)?,
            writers: Vec::new(),
        };
        let mut incomplete = Vec::new();
        let mut unread = None;
        programs.list.list(storage, None, |program| {
            match Contents::read(storage, program.account.number()) {
                Ok(contents) if contents.image.is_some() => {}
                Ok(_) => incomplete.push(program.hash),
                Err(error) => unread = Some(error),
            }
            true
        })?;
        for hash in &incomplete {
            programs.uninstall(storage, hash)?;
        }
        unread.map_or(Ok(programs), Err)
    }

    /// Begin to install the program with `manifest`, whose image has `image_size` bytes:
    /// its hash, and the slot of what writes the image, unless it is installed already.
    pub fn install(
        &mut self,
        storage: &Storage,
        manifest: &[u8],
        image_size: u64,
    ) -> Result<(ProgramHash, Option<usize>), Exception> {
        let (name, _) = declared(manifest)?;
        let hash = *blake3::hash(manifest).as_bytes();
        if self.find(storage, &hash).is_ok() {
            return Ok((hash, None));
        }
        // Somebody may have begun.
        if self.search(storage, &hash)?.is_some() {
            self.uninstall(storage, &hash)?;
        }

        let begun = self.begin(storage, hash, name, manifest, image_size);
        if begun.is_err() {
            // What it made before it failed.
            if self.search(storage, &hash)?.is_some() {
                self.uninstall(storage, &hash)?;
            }
            storage.collect(storage.own())?;
        }
        Ok((hash, Some(begun?)))
    }

    /// Add the program to the list, with an account that has its manifest and room for its
    /// image: the slot of what writes that.
    fn begin(
        &mut self,
        storage: &Storage,
        hash: ProgramHash,
        name: String,
        manifest: &[u8],
        image_size: u64,
    ) -> Result<usize, Exception> {
        let limit = image_size.checked_add(BLOB_COST + MANIFEST_STORAGE);
        let limit = limit.ok_or_else(|| Exception::failed("too large an image"))?;
        // Without its control, as an entry's.
        let account = storage.child(storage.own(), limit)?.account;
        let at = account.number();
        let contents = Contents {
            manifest: manifest.into(),
            image: None,
        };
        contents.write(storage, at)?;
        let writer = storage.create_blob(at, image_size)?;

        let program = Installed {
            hash,
            name,
            account,
            before: None,
        };
        self.list.add(storage, program)?;
        let slot = writer.number();
        self.writers.push((hash, writer));
        Ok(slot)
    }

    /// The image of the program with `hash` is written: check it, and have it installed.
    pub fn complete(&mut self, storage: &Storage, hash: &ProgramHash) -> Result<(), Exception> {
        let writer = self.writers.iter().position(|(of, _)| of == hash);
        let writer = writer.ok_or_else(|| Exception::failed("nobody installs this program"))?;
        let (_, writer) = self.writers.swap_remove(writer);

        let completed = self.link_image(storage, hash, &writer);
        if completed.is_err() {
            self.uninstall(storage, hash)?;
        }
        completed
    }

    fn link_image(
        &self,
        storage: &Storage,
        hash: &ProgramHash,
        writer: &OwnedSlot,
    ) -> Result<(), Exception> {
        let program = self.search(storage, hash)?.ok_or_else(none_installed)?;
        let account = program.account.number();
        let mut contents = Contents::read(storage, account)?;
        let (_, expected) = declared(&contents.manifest)?;

        let (image, found) = storage.finish_blob(writer)?;
        if found != Some(expected) {
            return Err(Exception::failed("not the image that the manifest is for"));
        }
        contents.image = Some(image);
        contents.write(storage, account)
    }

    /// The program with `hash` in the list, complete or not.
    fn search(
        &self,
        storage: &Storage,
        hash: &ProgramHash,
    ) -> Result<Option<Installed>, Exception> {
        let found = self.list.search(storage, |program| program.hash == *hash)?;
        Ok(found.map(|found| found.placed.item))
    }

    /// The installed program with `hash`.
    pub fn find(&self, storage: &Storage, hash: &ProgramHash) -> Result<Installed, Exception> {
        let is_complete = !self.writers.iter().any(|(of, _)| of == hash);
        let found = self.search(storage, hash)?.filter(|_| is_complete);
        found.ok_or_else(none_installed)
    }

    /// Give `each` the installed programs before the one with the hash `after`, or all
    /// without, the last first, until it returns false: whether it had them all.
    pub fn list(
        &self,
        storage: &Storage,
        after: Option<&ProgramHash>,
        mut each: impl FnMut(&Installed) -> bool,
    ) -> Result<bool, Exception> {
        let after = match after {
            None => None,
            Some(after) => {
                let found = self
                    .list
                    .search(storage, |program| program.hash == *after)?;
                Some(found.ok_or_else(none_installed)?.placed)
            }
        };
        self.list.list(storage, after, |program| {
            let is_incomplete = self.writers.iter().any(|(of, _)| *of == program.hash);
            is_incomplete || each(program)
        })
    }

    /// Take the program with `hash` out of the list. It goes unless an entry has it.
    pub fn uninstall(&mut self, storage: &Storage, hash: &ProgramHash) -> Result<(), Exception> {
        self.writers.retain(|(of, _)| of != hash);
        let found = self.list.search(storage, |program| program.hash == *hash)?;
        let found = found.ok_or_else(none_installed)?;
        self.list.remove(storage, found)?;
        storage.collect(storage.own())
    }
}

fn none_installed() -> Exception {
    Exception::failed("no such program is installed")
}
