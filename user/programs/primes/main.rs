//! Counts the primes below a number, which it writes to the log and exits with. It isn't
//! part of the boot image: `tools/package.sh` packages it, to be installed on a running
//! machine.
//!
//! It keeps how far it got in its state (`primes.capnp`), now and then, and when it is
//! asked to finish: the next run goes on from there, also after the machine was turned off.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

/// Generated from the component schema of `primes`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod primes_capnp {
        include!(concat!(env!("OUT_DIR"), "/primes/primes_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::primes_capnp::{primes_bootstrap, progress};
use sap_channel::signal;
use sap_interfaces::rpc::{ref_, storage_account};
use sap_process::process_slot;
use sap_rpc::{Error, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::slot;
use sap_rt::{notification, parent, print, println, startup};

/// The id of the type of what it keeps. It only tells whoever looks what a ref has.
/// TODO: from the schema, once the generated code has them.
const PROGRESS_TYPE: u64 = 1;

/// How many numbers it looks at before it keeps how far it got.
const BETWEEN_SAVES: u64 = 10_000;

/// How far it got, in the root of its storage account.
struct Progress {
    root: Object,
    /// The hash of the value there, once there is one.
    hash: Option<[u8; 32]>,
    /// How many primes there are below `searched`.
    searched: u64,
    found: u64,
}

impl Progress {
    /// What the last run kept in the storage account `account`. `first` is the first of two
    /// free slots, for the root and for capabilities to arrive in.
    fn read(account: usize, first: usize) -> Result<Self, Error> {
        let object = |capability| Object {
            capability,
            window: Window {
                space: process_slot::CNODE,
                first: first + 1,
                count: 1,
            },
        };
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut account = storage_account::Client(object(account));
        let reply = account.root(&mut words, |_, _| ())?;
        let arrived = reply.get()?.ref_slot(&reply.capabilities());
        let moved = slot(first).move_from(slot(arrived.ok_or(Error::Malformed)?));
        moved.expect("primes: a free slot");
        drop(reply);

        let mut root = ref_::Client(object(first));
        let reply = root.read(&mut words, |_, _| ())?;
        let results = reply.get()?;
        let hash = results.get_hash().map_err(|_| Error::Malformed)?;
        let kept = results.get_value().get_as::<progress::Reader>();
        let kept = kept.map_err(|_| Error::Malformed)?;
        Ok(Progress {
            root: object(first),
            hash: hash.try_into().ok(),
            searched: kept.get_searched(),
            found: kept.get_found(),
        })
    }

    /// Keep it, in place of what was kept before.
    fn write(&mut self) -> Result<(), Error> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let mut root = ref_::Client(self.root);
        let reply = root.write(&mut words, |mut params, _| {
            if let Some(hash) = &self.hash {
                params.set_expected(hash);
            }
            params.set_type(PROGRESS_TYPE);
            let mut progress = params.init_value().init_as::<progress::Builder>();
            progress.set_searched(self.searched);
            progress.set_found(self.found);
        })?;
        let results = reply.get()?;
        assert!(results.get_written(), "primes: another value is there");
        let hash = results.get_hash().map_err(|_| Error::Malformed)?;
        self.hash = hash.try_into().ok();
        Ok(())
    }

    /// Go on to `below`, or until the notification in slot `own` says to finish.
    fn go_on(&mut self, below: u64, own: usize) -> Result<(), Error> {
        while self.searched < below {
            let to = below.min(self.searched + BETWEEN_SAVES);
            self.found += (self.searched..to).filter(|&n| is_prime(n)).count() as u64;
            self.searched = to;
            self.write()?;

            let signals = notification::poll(own).expect("primes: its notification");
            if signals.unwrap_or(0) & signal::FINISH != 0 {
                break;
            }
        }
        Ok(())
    }
}

fn is_prime(n: u64) -> bool {
    let mut divisors = (2..).take_while(|d| d * d <= n);
    n > 1 && divisors.all(|d| !n.is_multiple_of(d))
}

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<primes_bootstrap::Reader>()
        .expect("primes: bootstrap message");
    let import = |index| startup::import(startup, index).expect("primes: no such import");
    print::set_log(import(bootstrap.get_log()));

    let own = startup.free.start;
    parent::notification(own).expect("primes: its notification");
    let progress = Progress::read(import(bootstrap.get_state()), own + 1);
    let mut progress = progress.expect("primes: what it kept");
    let before = progress.searched;
    if before > 0 {
        println!("going on from {before}");
    }

    let below = bootstrap.get_below();
    progress
        .go_on(below, own)
        .expect("primes: keep the progress");
    let Progress {
        searched, found, ..
    } = progress;
    println!("{found} primes below {searched}");
    sap_rt::exit(found as usize)
}
