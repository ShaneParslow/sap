//! A test program that keeps state: it counts how often it has run, writes the
//! count to the log, and exits with it, or with 0 if the store refuses. (With
//! `isQuiet`, 0 is success, as usual.) With `stays`, it doesn't exit by itself.
//!
//! Its state (`tally.capnp`) is in the storage account it gets as an argument.
//! The count isn't in the account's root but in a ref of its own, so that a
//! second run only finds it through a capability that the first one stored.
//! Each run also makes a ref that it doesn't store, for its launcher to free, and
//! puts something in its temporary account, which it must be the first to use.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `tally`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod tally_capnp {
        include!(concat!(env!("OUT_DIR"), "/tally/tally_capnp.rs"));
    }
    include!(concat!(env!("OUT_DIR"), "/rpc.rs"));
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::tally_capnp::{count, tally_bootstrap, tally_state};
use sap_interfaces::rpc::{ref_, storage_account};
use sap_process::process_slot;
use sap_rpc::{Error, Give, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::slot;
use sap_rt::{parent, print, println, startup};

/// The ids of the types of its values. They only tell whoever looks what a ref
/// has.
/// TODO: from the schema, once the generated code has them.
const STATE_TYPE: u64 = 1;
const COUNT_TYPE: u64 = 2;

/// The hash of a ref's value, which a write names to replace it.
type Hash = [u8; 32];

/// The capabilities it uses: slots of its CNode.
struct Slots {
    /// Where one arrives with an answer; each call brings at most one.
    arriving: usize,
    root: usize,
    count: usize,
    temporary_root: usize,
}

impl Slots {
    fn object(&self, capability: usize) -> Object {
        Object {
            capability,
            window: Window {
                space: process_slot::CNODE,
                first: self.arriving,
                count: 1,
            },
        }
    }
}

/// Move the capability in slot `arrived` to slot `to`.
fn keep(arrived: Option<usize>, to: usize) {
    let arrived = arrived.expect("tally: a capability in the answer");
    let moved = slot(to).move_from(slot(arrived));
    moved.expect("tally: keep a capability");
}

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<tally_bootstrap::Reader>()
        .expect("tally: bootstrap message");
    let import = |index| startup::import(startup, index).expect("tally: no such import");
    print::set_log(import(bootstrap.get_log()));
    let account = import(bootstrap.get_state());
    let is_quiet = bootstrap.get_is_quiet();

    let first = startup.free.start;
    let slots = Slots {
        arriving: first,
        root: first + 1,
        count: first + 2,
        temporary_root: first + 3,
    };
    let temporary = import(bootstrap.get_temporary());
    match count_run(&slots, account).and_then(|runs| {
        use_temporary(&slots, temporary)?;
        Ok(runs)
    }) {
        Ok(runs) => {
            println!("run {runs}");
            if bootstrap.get_stays() {
                let own = first + 4;
                parent::notification(own).expect("tally: its notification");
                parent::wait_to_finish(own).expect("tally: wait");
            }
            sap_rt::exit(if is_quiet { 0 } else { runs as usize })
        }
        Err(error) => {
            println!("can't count this run: {error:?}");
            sap_rt::exit(if is_quiet { 1 } else { 0 })
        }
    }
}

/// Count this run in the state in `account`: which one it is.
fn count_run(slots: &Slots, account: usize) -> Result<u64, Error> {
    let mut account = storage_account::Client(slots.object(account));
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let reply = account.root(&mut words, |_, _| ())?;
    keep(reply.get()?.ref_slot(&reply.capabilities()), slots.root);
    drop(reply);

    if !find_count(slots)? {
        // The first run: a count, kept in the root.
        let reply = account.create(&mut words, |_, _| ())?;
        keep(reply.get()?.ref_slot(&reply.capabilities()), slots.count);
        drop(reply);
        write(slots, slots.root, None, |mut params, gives| {
            params.set_type(STATE_TYPE);
            let mut state = params.init_value().init_as::<tally_state::Builder>();
            state.give_count(gives, Give::copy(slots.count));
        })?;
    }

    let mut count = ref_::Client(slots.object(slots.count));
    let reply = count.read(&mut words, |_, _| ())?;
    let results = reply.get()?;
    let old = results.get_value().get_as::<count::Reader>();
    let runs = old.map_err(|_| Error::Malformed)?.get_runs() + 1;
    let hash = results.get_hash().map_err(|_| Error::Malformed)?;
    let hash: Option<Hash> = hash.try_into().ok();
    drop(reply);
    write(slots, slots.count, hash, |mut params, _| {
        params.set_type(COUNT_TYPE);
        let mut count = params.init_value().init_as::<count::Builder>();
        count.set_runs(runs);
    })?;

    // One that nothing leads to.
    account.create(&mut words, |_, _| ())?;
    account.save(&mut words, |_, _| ())?;
    Ok(runs)
}

/// Put a capability to the count into the root of `account`, where nothing is yet.
fn use_temporary(slots: &Slots, account: usize) -> Result<(), Error> {
    let mut account = storage_account::Client(slots.object(account));
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let reply = account.root(&mut words, |_, _| ())?;
    let root = slots.temporary_root;
    keep(reply.get()?.ref_slot(&reply.capabilities()), root);
    drop(reply);

    // Refused if there is a value.
    write(slots, root, None, |mut params, gives| {
        params.set_type(STATE_TYPE);
        let mut state = params.init_value().init_as::<tally_state::Builder>();
        state.give_count(gives, Give::copy(slots.count));
    })
}

/// Put the capability to the count, if the root has it, into its slot.
fn find_count(slots: &Slots) -> Result<bool, Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut root = ref_::Client(slots.object(slots.root));
    let reply = root.read(&mut words, |_, _| ())?;
    let results = reply.get()?;
    if !results.has_value() {
        return Ok(false);
    }
    let state = results.get_value().get_as::<tally_state::Reader>();
    let state = state.map_err(|_| Error::Malformed)?;
    keep(state.count_slot(&reply.capabilities()), slots.count);
    Ok(true)
}

/// Write what `build` does into `holder`, whose value has the hash `expected`.
fn write(
    slots: &Slots,
    holder: usize,
    expected: Option<Hash>,
    build: impl FnOnce(
        sap_interfaces::store_capnp::ref_::write_params::Builder<'_>,
        &mut sap_rpc::Gives,
    ),
) -> Result<(), Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut holder = ref_::Client(slots.object(holder));
    let reply = holder.write(&mut words, |mut params, gives| {
        if let Some(hash) = &expected {
            params.set_expected(hash);
        }
        build(params, gives);
    })?;
    assert!(reply.get()?.get_written(), "tally: another value is there");
    Ok(())
}
