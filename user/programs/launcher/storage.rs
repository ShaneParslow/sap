//! Calls on the store (`interfaces/system/store.capnp`), about the launcher's own storage
//! account and those it makes: what `list`, `entries` and `installed` keep things with.

use sap_interfaces::rpc::{blob_writer, ref_, storage_account, storage_control};
use sap_interfaces::store_capnp::ref_::write_params;
use sap_process::process_slot;
use sap_rpc::{Capabilities, Error, Exception, Gives, Kind, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};

/// The most capabilities an answer of the store's brings: those of an entry.
const MAX_ARRIVING: usize = 3;

/// Memory for the messages of one call.
type Words = [u64; MAX_MESSAGE_LENGTH];

const fn words() -> Words {
    [0; MAX_MESSAGE_LENGTH]
}

/// The hash of a value; `None` for a ref without one.
pub type Hash = Option<[u8; 32]>;

/// The launcher's storage account.
pub struct Storage {
    /// Where capabilities arrive.
    window: Window,
    account: usize,
}

/// An account that was made, and what ends it.
pub struct Made {
    pub account: OwnedSlot,
    pub control: OwnedSlot,
}

/// What to answer when a call on the store failed: what the store said, if it
/// did.
fn failed(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        _ => Exception::new(Kind::Disconnected, "the store doesn't answer"),
    }
}

pub fn unreadable(_: capnp::Error) -> Exception {
    Exception::failed("the launcher's state can't be read")
}

/// The capability that arrived in a slot, if one did, in one of its own.
pub fn keep(arrived: Option<usize>) -> Result<OwnedSlot, Exception> {
    arrived
        .and_then(OwnedSlot::take)
        .ok_or_else(|| Exception::failed("a capability of the launcher's state is gone"))
}

impl Storage {
    /// The account in slot `account`.
    pub fn new(account: usize) -> Self {
        let window = Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_ARRIVING).expect("launcher: slots"),
            count: MAX_ARRIVING,
        };
        Storage { window, account }
    }

    /// The launcher's own.
    pub fn own(&self) -> usize {
        self.account
    }

    fn object(&self, capability: usize) -> Object {
        Object {
            capability,
            window: self.window,
        }
    }

    /// The root of `account`.
    pub fn root(&self, account: usize) -> Result<OwnedSlot, Exception> {
        let mut client = storage_account::Client(self.object(account));
        let mut words = words();
        let reply = client.root(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        keep(results.ref_slot(&reply.capabilities()))
    }

    /// A new ref of the launcher's own account.
    pub fn create(&self) -> Result<OwnedSlot, Exception> {
        let mut client = storage_account::Client(self.object(self.account));
        let mut words = words();
        let reply = client.create(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        keep(results.ref_slot(&reply.capabilities()))
    }

    /// What `take` makes of the value of `holder`, and that value's hash.
    pub fn read<R>(
        &self,
        holder: &OwnedSlot,
        take: impl FnOnce(capnp::any_pointer::Reader, &Capabilities) -> Result<R, Exception>,
    ) -> Result<(R, Hash), Exception> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.number()));
        let reply = holder.read(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let hash = results.get_hash()?.try_into().ok();
        Ok((take(results.get_value(), &reply.capabilities())?, hash))
    }

    /// Replace the value of `holder`, which has the hash `expected`, with what
    /// `build` writes, of the type with the id `type_id`.
    pub fn write(
        &self,
        holder: &OwnedSlot,
        expected: Hash,
        type_id: u64,
        build: impl FnOnce(capnp::any_pointer::Builder, &mut Gives),
    ) -> Result<(), Exception> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.number()));
        let build = |mut params: write_params::Builder, gives: &mut Gives| {
            if let Some(hash) = &expected {
                params.set_expected(hash);
            }
            params.set_type(type_id);
            build(params.init_value(), gives);
        };
        let written = holder.write(&mut words, build).map_err(failed)?;
        if !written.get().map_err(failed)?.get_written() {
            return Err(Exception::failed(
                "someone else writes the launcher's state",
            ));
        }
        Ok(())
    }

    /// A new account under `account`, which may use `limit` bytes.
    pub fn child(&self, account: usize, limit: u64) -> Result<Made, Exception> {
        let mut client = storage_account::Client(self.object(account));
        let mut words = words();
        let reply = client.child(&mut words, |mut params, _| params.set_limit(limit));
        let reply = reply.map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let capabilities = reply.capabilities();
        Ok(Made {
            account: keep(results.account_slot(&capabilities))?,
            control: keep(results.control_slot(&capabilities))?,
        })
    }

    /// End an account.
    pub fn end(&self, made: Made) -> Result<(), Exception> {
        let mut control = storage_control::Client(self.object(made.control.number()));
        let mut words = words();
        control.end(&mut words, |_, _| ()).map(drop).map_err(failed)
    }

    /// Free what was made with `account` and nothing leads to.
    pub fn collect(&self, account: usize) -> Result<(), Exception> {
        let mut account = storage_account::Client(self.object(account));
        let mut words = words();
        let collected = account.collect(&mut words, |_, _| ());
        collected.map(drop).map_err(failed)
    }

    /// Have the store save everything, what programs wrote too.
    pub fn save(&self) -> Result<(), Exception> {
        let mut account = storage_account::Client(self.object(self.account));
        let mut words = words();
        let saved = account.save(&mut words, |_, _| ());
        saved.map(drop).map_err(failed)
    }

    /// How many bytes are stored with `account`, and its limit.
    pub fn usage(&self, account: usize) -> Result<(u64, u64), Exception> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account));
        let reply = account.usage(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        Ok((results.get_used(), results.get_limit()))
    }

    /// What writes a new blob of `account`'s, of `size` bytes.
    pub fn create_blob(&self, account: usize, size: u64) -> Result<OwnedSlot, Exception> {
        let mut account = storage_account::Client(self.object(account));
        let mut words = words();
        let reply = account.create_blob(&mut words, |mut params, _| params.set_size(size));
        let reply = reply.map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        keep(results.writer_slot(&reply.capabilities()))
    }

    /// The blob that `writer` has written all of, and its hash.
    pub fn finish_blob(&self, writer: &OwnedSlot) -> Result<(OwnedSlot, Hash), Exception> {
        let mut writer = blob_writer::Client(self.object(writer.number()));
        let mut words = words();
        let reply = writer.finish(&mut words, |_, _| ()).map_err(failed)?;
        let results = reply.get().map_err(failed)?;
        let hash = results.get_hash()?.try_into().ok();
        Ok((keep(results.blob_slot(&reply.capabilities()))?, hash))
    }
}
