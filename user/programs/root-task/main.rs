//! The root task: the first program, which the kernel starts with all the
//! authority there is (`kernel/root_task.rs`). It is the only one that knows
//! what the kernel hands over at boot (`BootInfo`), and turns that into what
//! the two programs everything else needs start with:
//!
//! - the memory manager gets the machine's RAM, and serves memory accounts
//!   from it (`interfaces/system/memory.capnp`);
//! - the supervisor gets the root account, which is all of that memory, the
//!   ASID pool, the machine's devices (`machine`), the programs it can start,
//!   and a composition to run (`user/programs/supervisor`). Everything else
//!   runs under it.
//!
//! Then the root task only waits for one of them to end, which ends the
//! boot. It keeps the originals of what it gave them.
//!
//! Its output goes to the debug console, as there is no log yet.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod machine;

use alloc::vec::Vec;

use sap_interfaces::memory_capnp::{MEMORY_STATUS, ROOT_ACCOUNT};
use sap_loader::{self as loader, Give, LAUNCH, Launch, Parent, Slots};
use sap_process::{parent, startup_flags};
use sap_rt::abi::root_task::{BootInfo, UntypedDesc, slot};
use sap_rt::abi::{fault, object, rights};
use sap_rt::address::mapped;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::slot;
use sap_rt::{account, endpoint, print, println, slots, tcb, untyped};

/// The memory manager's image and bootstrap message (`build.rs`).
static MEMORY: &[u8] = include_bytes!(env!("MEMORY_ELF"));
static MEMORY_BOOTSTRAP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memory-bootstrap.bin"));

/// The supervisor's: its bootstrap message has every other program.
static SUPERVISOR: &[u8] = include_bytes!(env!("SUPERVISOR_ELF"));
static SUPERVISOR_BOOTSTRAP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/supervisor-bootstrap.bin"));

/// Where the root task's heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
/// Where the loader fills pages for the processes the root task starts.
const SCRATCH: usize = 0x38_0000_0000;

/// log2 of the untyped memory the memory manager is made from, and of the
/// part of it the manager gets for its heap.
const MEMORY_BITS: usize = 22;
const MEMORY_SPARE_BITS: usize = 20;
/// log2 of the memory the supervisor's process is made from, which is mostly
/// its bootstrap message's.
const SUPERVISOR_BITS: u8 = 23;

/// Badges on the capabilities the two programs report their end through,
/// faults included.
const MEMORY_BADGE: usize = 1;
const SUPERVISOR_BADGE: usize = 2;

/// The root task's entry point: start the memory manager and the supervisor,
/// then wait for either to end.
#[unsafe(no_mangle)]
fn sap_main(boot_info: usize, _: usize, _: usize) -> ! {
    // SAFETY: the kernel passes the address of the read-only boot-info page.
    let info = unsafe { &*mapped::<BootInfo>(boot_info) };
    report(info);

    // For itself, the smallest region that will do, so the large ones go to
    // the memory manager.
    let own = smallest_region(info, 21, None);
    let for_manager = smallest_region(info, MEMORY_BITS, Some(own));
    runtime::start(Resources {
        cnode_radix: info.cnode_radix,
        slots: info.empty.start..info.empty.end,
        memory: Memory::Untyped(own),
        vspace: slot::VSPACE,
        heap: HEAP,
    });

    let ends = new_object(own, object::ENDPOINT, 0);
    let loader = Parent {
        cnode: slot::CNODE,
        vspace: slot::VSPACE,
        asid_pool: slot::ASID_POOL,
        authority: slot::TCB,
        untyped: own,
        scratch: SCRATCH,
        timer_hz: info.timer_hz,
        flags: if info.cheri != 0 {
            startup_flags::CHERI
        } else {
            0
        },
    };

    let ram: Vec<usize> = regions(info)
        .map(|(cap, _)| cap)
        .filter(|&cap| cap != own && cap != for_manager)
        .collect();
    let accounts = new_object(own, object::ENDPOINT, 0);
    let manager = Parent {
        untyped: new_object(for_manager, object::UNTYPED, MEMORY_BITS),
        ..loader
    };
    start_memory_manager(&manager, accounts, &ram, ends);

    // The memory manager knows both by their badges.
    let holder_rights = rights::WRITE | rights::GRANT_REPLY;
    let account = new_badged(accounts, holder_rights, ROOT_ACCOUNT as usize);
    let status = new_badged(accounts, holder_rights, MEMORY_STATUS as usize);
    let machine = machine::make(info, own);
    start_supervisor(&loader, account, [status, machine], ends);

    wait(ends, new_object(own, object::REPLY, 0))
}

/// Print what the kernel handed over.
fn report(info: &BootInfo) {
    let bytes: usize = regions(info).map(|(_, r)| 1usize << r.size_bits).sum();
    let largest = regions(info).map(|(_, r)| r.size_bits).max().unwrap_or(0);
    println!(
        "root task: {} image frames, {} page tables, {} untyped ({} MiB, largest 2^{largest}), \
         slots {}..{} free",
        info.image_frames.len(),
        info.image_paging.len(),
        info.untyped.len(),
        bytes >> 20,
        info.empty.start,
        info.empty.end
    );
}

/// The untyped regions that are RAM, in boot order: each one's slot and
/// description.
fn regions(info: &BootInfo) -> impl Iterator<Item = (usize, &UntypedDesc)> {
    (info.untyped.start..info.untyped.end)
        .zip(&info.untyped_list)
        .filter(|(_, region)| region.is_device == 0)
}

/// The smallest region of RAM of at least 2^`bits` bytes, other than
/// `except`.
fn smallest_region(info: &BootInfo, bits: usize, except: Option<usize>) -> usize {
    regions(info)
        .filter(|&(cap, region)| region.size_bits as usize >= bits && Some(cap) != except)
        .min_by_key(|(_, region)| region.size_bits)
        .map(|(cap, _)| cap)
        .unwrap_or_else(|| panic!("root task: no untyped region of 2^{bits} bytes"))
}

/// An empty slot, reserved for the caller.
fn new_slot() -> usize {
    slots::alloc().expect("root task: out of slots")
}

/// Make an object from the untyped memory `from`, in a new slot. `size_bits`
/// counts only for types without a fixed size.
fn new_object(from: usize, object_type: usize, size_bits: usize) -> usize {
    let at = new_slot();
    untyped::retype(from, object_type, size_bits, slot(at), 1).expect("root task: retype");
    at
}

/// A copy of the capability to `endpoint` with `rights` and `badge`, in a new
/// slot.
fn new_badged(endpoint: usize, rights: usize, badge: usize) -> usize {
    let at = new_slot();
    slot(at)
        .mint_from(slot(endpoint), rights, badge)
        .expect("root task: badge");
    at
}

/// Start the memory manager, made from `loader`'s untyped memory: it
/// serves accounts on the endpoint `accounts` from the untyped regions `ram`,
/// and its end is reported on `ends`.
fn start_memory_manager(loader: &Parent, accounts: usize, ram: &[usize], ends: usize) {
    // Copies: the root task keeps the right to revoke them.
    let copy = |&cap: &usize| (cap, Give::Copy(rights::ALL));
    let imports: Vec<(usize, Give)> = [accounts].iter().chain(ram).map(copy).collect();
    let launch = Launch {
        cnode_radix: 12,
        spare_bits: Some(MEMORY_SPARE_BITS),
        imports: &imports,
        bootstrap: MEMORY_BOOTSTRAP,
        ..LAUNCH
    };
    start(
        "the memory manager",
        MEMORY,
        loader,
        launch,
        ends,
        MEMORY_BADGE,
    );
}

/// Start the supervisor, made from memory of the root account, `account`,
/// which it gets as its own, with the memory manager's status and the machine's
/// devices, `holds`; its end is reported on `ends`.
fn start_supervisor(loader: &Parent, account: usize, holds: [usize; 2], ends: usize) {
    let memory = new_slot();
    account::allocate(account, SUPERVISOR_BITS, slot(memory))
        .expect("root task: memory for the supervisor");
    let loader = Parent {
        untyped: memory,
        ..*loader
    };

    // As the build numbers them (`tools/manifests`).
    let [status, machine] = holds;
    let launch = Launch {
        // It gives its components their priorities.
        max_priority: 255,
        cnode_radix: 12,
        stack_pages: 16,
        account: Some(account),
        imports: &[
            (slot::ASID_POOL, Give::Copy(rights::ALL)),
            (status, Give::Copy(rights::ALL)),
            (machine, Give::Copy(rights::ALL)),
        ],
        bootstrap: SUPERVISOR_BOOTSTRAP,
        ..LAUNCH
    };
    start(
        "the supervisor",
        SUPERVISOR,
        &loader,
        launch,
        ends,
        SUPERVISOR_BADGE,
    );
}

/// Build a process from `image` as `launch` says, at the highest priority,
/// and start it. It reports its exit and its faults on `ends`, with `badge`.
fn start(name: &str, image: &[u8], loader: &Parent, launch: Launch, ends: usize, badge: usize) {
    let end = new_badged(ends, rights::WRITE | rights::GRANT, badge);
    let launch = Launch {
        priority: 255,
        parent_endpoint: Some(end),
        ..launch
    };

    // A slot for each page of the process, and some for its other objects
    // and page tables.
    const PAGE: usize = 4096;
    let pages = (image.len() + launch.bootstrap.len()).div_ceil(PAGE) + launch.stack_pages;
    let count = pages + 64;
    let first = slots::alloc_range(count).expect("root task: slots for a process");
    let mut slots = Slots {
        next: first,
        end: first + count,
    };

    let process = loader::load(image, loader, &mut slots, &launch)
        .unwrap_or_else(|error| panic!("root task: loading {name}: {error:?}"));
    tcb::set_fault_handler(process.tcb, Some(end)).expect("root task: a fault handler");
    process.start().expect("root task: start a process");
    println!(
        "root task: started {name} ({} KiB image)",
        image.len() / 1024
    );
}

/// Wait on `ends` for the memory manager or the supervisor to end, and stop
/// the machine: with success if the supervisor exited with 0.
fn wait(ends: usize, reply: usize) -> ! {
    let mut words = [0; fault::LENGTH];
    let message = endpoint::recv(ends, reply, &mut words).expect("root task: receive");
    let name = match message.badge {
        MEMORY_BADGE => "the memory manager",
        _ => "the supervisor",
    };

    if message.info.label() == parent::EXIT {
        println!("root task: {name} exited with code {}", words[0]);
        print::halt(message.badge != SUPERVISOR_BADGE || words[0] != 0);
    }
    println!(
        "root task: {name} faulted at pc {:#x}, address {:#x}, cause {}",
        words[fault::PC],
        words[fault::ADDRESS],
        words[fault::CAUSE]
    );
    print::halt(true)
}
