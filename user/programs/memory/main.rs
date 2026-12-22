//! The memory manager: holds the machine's RAM, as untyped regions from the
//! root task, which starts it, and serves memory accounts
//! (`interfaces/system/memory.capnp`) from it, as one pool.
//!
//! `pool` hands RAM out in chunks and takes it back; `accounts` keeps who
//! holds and may hold how much; `serve` answers the calls on an account. Their
//! records are in `table`s, which `room` grows and shrinks with memory of the
//! pool, so the manager holds more only while others do. This file starts it and
//! receives the calls.
//!
//! Each account's capabilities are badged copies of capabilities to the
//! manager's endpoint it mints and keeps, so ending an account revokes them
//! (`accounts::named_by` has the badges). The root account's are minted by the
//! root task instead (`ROOT_ACCOUNT`, `ROOT_CONTROL`).
//!
//! Its output goes to the debug console: it starts first.
//! TODO: crash recovery: if the manager dies, its originals go, and the
//! chunks out can't be reclaimed (design/memory.md in sap-docs).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod accounts;
mod hand;
mod pool;
mod room;
mod serve;
mod table;

/// Generated from its bootstrap message's schema (`memory.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod memory_capnp {
        include!(concat!(env!("OUT_DIR"), "/memory/memory_capnp.rs"));
    }
}

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::memory_capnp::memory_bootstrap;
use sap_interfaces::memory_capnp::{MEMORY_STATUS, ROOT_ACCOUNT, ROOT_CONTROL, Status};
use sap_process::{Startup, process_slot};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{identify, object};
use sap_rt::endpoint;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::slot;
use sap_rt::{println, startup, untyped};

use crate::accounts::{Accounts, named_by};
use crate::hand::Hand;
use crate::pool::Pool;

const _: () = assert!(
    ROOT_ACCOUNT == 2 && ROOT_CONTROL == 3,
    "the root account is index 0"
);

/// Where the manager's heap grows, from its spare untyped.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

/// The memory manager's entry point: take the RAM, then serve accounts,
/// forever.
#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    let reply = free.start;
    untyped::retype(process_slot::UNTYPED, object::REPLY, 0, slot(reply), 1)
        .expect("memory: reply object");
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start + 1..free.end,
        memory: Memory::Untyped(process_slot::UNTYPED),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let (endpoint, pool) = resources(startup).expect("memory: bootstrap message");
    println!(
        "memory: {} MiB of RAM in {} regions",
        pool.total >> 20,
        pool.pairs.iter().count()
    );
    let mut accounts = Accounts::new(endpoint, pool);
    room::add_first_shelf(&mut accounts.accounts);
    accounts.add_first();
    receive(accounts, endpoint, reply)
}

/// The manager's endpoint and its RAM from its bootstrap message: the imports
/// from `ram` to the end, each described by identifying it.
fn resources(startup: &'static Startup) -> Result<(usize, Pool), capnp::Error> {
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let imports = reader.get_root::<memory_bootstrap::Reader>()?;
    let import = |index: u32| startup::import(startup, index).expect("memory: no such import");

    // Twice the room `room` keeps, so that starting takes nothing of the pool.
    let mut pool = Pool::new(Hand::new());
    room::add_first_shelf(&mut pool.pairs);
    room::add_first_shelf(&mut pool.pairs);
    for cap in import(imports.get_ram())..startup.imports.end {
        let region = slot(cap).identify().expect("memory: a RAM import");
        assert!(
            region.object_type == object::UNTYPED && region.flags & identify::DEVICE == 0,
            "memory: RAM that isn't RAM"
        );
        pool.add_region(cap, region.size_bits as u8, region.paddr as u64);
    }
    Ok((import(imports.get_endpoint()), pool))
}

/// Receive calls on `endpoint` and answer them with the reply object `reply`,
/// forever.
fn receive(mut accounts: Accounts, endpoint: usize, reply: usize) -> ! {
    let mut words = [0usize; MAX_MESSAGE_LENGTH];
    let mut out = [0usize; 16];
    // Nothing sends the manager capabilities.
    endpoint::set_receive_window(slot(0), 0);
    loop {
        let message = endpoint::recv(endpoint, reply, &mut words).expect("memory: receive");
        let label = message.info.label();
        let words = &words[..message.info.length()];

        let (index, is_control) = named_by(message.badge);
        let answer = match accounts.get(index) {
            _ if message.badge == MEMORY_STATUS as usize => {
                serve::serve_status(&accounts, label, &mut out)
            }
            Some(_) => serve::serve(&mut accounts, index, is_control, label, words, &mut out),
            None => Err(Status::BadRequest),
        };
        let _ = match answer {
            Ok((length, caps)) => {
                endpoint::reply(reply, Status::Ok as usize, &out[..length], &caps)
            }
            Err(status) => endpoint::reply(reply, status as usize, &[], &[]),
        };
        accounts.keep_room();
    }
}
