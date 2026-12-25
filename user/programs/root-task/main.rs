//! The root task: the first program, which the kernel starts with all the
//! authority there is (`kernel/root_task.rs`). It is the only one that knows
//! what the kernel hands over at boot (`BootInfo`), and turns that into what
//! the three programs everything else needs start with:
//!
//! - the memory manager gets the machine's RAM, and serves memory accounts
//!   from it (`interfaces/system/memory.capnp`);
//! - the supervisor gets the root account, which is all of that memory, the
//!   ASID pool, the machine's devices (`machine`), and a composition to run
//!   (`user/programs/supervisor`). Everything else runs under it;
//! - the loader gets the programs that can be started, and the ASID pool, which that
//!   takes (`user/programs/loader`). The supervisor has it as its first instance.
//!
//! Then the root task only waits for the first two to end, which ends the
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
use core::iter;

use sap_interfaces::loader_capnp::{LOADERS_PARENT, LOADING};
use sap_interfaces::memory_capnp::{MEMORY_STATUS, ROOT_ACCOUNT};
use sap_loader::{self as loader, Give, LAUNCH, Launch, Parent, Slots};
use sap_process::{parent, startup_flags};
use sap_rt::abi::root_task::{BootInfo, UntypedDesc, slot as root_slot};
use sap_rt::abi::{fault, object, rights};
use sap_rt::address::mapped;
use sap_rt::cnode::SlotRef;
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::slot;
use sap_rt::{account, endpoint, print, println, slots, tcb, untyped};

/// The memory manager's image and bootstrap message (`build.rs`).
static MEMORY: &[u8] = include_bytes!(env!("MEMORY_ELF"));
static MEMORY_BOOTSTRAP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memory-bootstrap.bin"));

/// The supervisor's: its bootstrap message says what to run.
static SUPERVISOR: &[u8] = include_bytes!(env!("SUPERVISOR_ELF"));
static SUPERVISOR_BOOTSTRAP: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/supervisor-bootstrap.bin"));

/// The loader's: its bootstrap message has every other program.
static LOADER: &[u8] = include_bytes!(env!("LOADER_ELF"));
static LOADER_BOOTSTRAP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/loader-bootstrap.bin"));

/// Where the root task's heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
/// Where the loader fills pages for the processes the root task starts.
const SCRATCH: usize = 0x38_0000_0000;

/// log2 of the untyped memory the memory manager is made from, and of the
/// part of it the manager gets for its heap.
const MEMORY_BITS: usize = 22;
const MEMORY_SPARE_BITS: usize = 20;
/// log2 of the memory the supervisor's process is made from.
const SUPERVISOR_BITS: u8 = 20;
/// What the loader's process takes at most besides its image and its bootstrap message,
/// which has all programs' images; and what its account has at least besides the process,
/// for its heap and threads.
const LOADER_EXTRA: usize = 1 << 20;
const LOADER_HEAP: u64 = 2 << 20;

/// Badges on the capabilities the two programs report their end through,
/// faults included.
const MEMORY_BADGE: u64 = 1;
const SUPERVISOR_BADGE: u64 = 2;
/// The rights of those capabilities.
const END_RIGHTS: usize = rights::WRITE | rights::GRANT;

/// The root task's entry point: start the memory manager, the supervisor and the loader,
/// then wait for either of the first two to end.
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
        vspace: root_slot::VSPACE,
        heap: HEAP,
    });

    let ends = new_object(own, object::ENDPOINT, 0);
    let parent = Parent {
        cnode: root_slot::CNODE,
        vspace: root_slot::VSPACE,
        asid_pool: root_slot::ASID_POOL,
        authority: root_slot::TCB,
        untyped: own,
        scratch: SCRATCH,
        timer_hz: info.timer_hz,
        flags: if info.cheri != 0 {
            startup_flags::CHERI
        } else {
            0
        },
    };

    // For the scratch address, which all of them are filled at.
    const TABLES: usize = 4;
    let tables = slots::alloc_range(TABLES).expect("root task: slots for page tables");
    let mut tables = Slots {
        next: tables,
        end: tables + TABLES,
    };
    let prepared = parent.prepare(&mut tables);
    prepared.expect("root task: page tables");

    let ram: Vec<usize> = regions(info)
        .map(|(cap, _)| cap)
        .filter(|&cap| cap != own && cap != for_manager)
        .collect();
    let accounts = new_object(own, object::ENDPOINT, 0);
    let manager = Parent {
        untyped: new_object(for_manager, object::UNTYPED, MEMORY_BITS),
        ..parent
    };
    start_memory_manager(&manager, accounts, &ram, ends);

    // The memory manager knows both by their badges.
    let holder_rights = rights::WRITE | rights::GRANT_REPLY;
    let account = new_badged(accounts, holder_rights, ROOT_ACCOUNT);
    let status = new_badged(accounts, holder_rights, MEMORY_STATUS);
    let machine = machine::make(info, own);

    // What the supervisor and the loader reach each other by.
    let between = Between {
        supervisor: new_object(own, object::ENDPOINT, 0),
        loader: new_object(own, object::NOTIFICATION, 0),
        account: slots::alloc_range(2).expect("root task: slots for an account"),
    };
    // More threads, if programs come from sources that don't answer (`loader/pool.rs`).
    let usage = account::usage(account).expect("root task: the root account");
    let reservation = LOADER_HEAP + (1 << loader_bits());
    let made = account::child(account, reservation, usage.limit, slot(between.account));
    made.expect("root task: an account for the loader");
    start_supervisor(&parent, account, [status, machine], &between, ends);
    start_loader(&parent, &between);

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
fn new_badged(endpoint: usize, rights: usize, badge: u64) -> usize {
    let at = new_slot();
    slot(at)
        .mint_from(slot(endpoint), rights, badge)
        .expect("root task: badge");
    at
}

/// Start the memory manager, made from `parent`'s untyped memory: it
/// serves accounts on the endpoint `accounts` from the untyped regions `ram`,
/// and its end is reported on `ends`.
fn start_memory_manager(parent: &Parent, accounts: usize, ram: &[usize], ends: usize) {
    // Copies: the root task keeps the right to revoke them.
    let given = iter::once(accounts).chain(ram.iter().copied());
    let imports: Vec<(SlotRef, Give)> = given.map(copy).collect();
    let launch = Launch {
        cnode_radix: 12,
        spare_bits: Some(MEMORY_SPARE_BITS),
        imports: &imports,
        bootstrap: MEMORY_BOOTSTRAP,
        ..LAUNCH
    };
    let end = new_badged(ends, END_RIGHTS, MEMORY_BADGE);
    start("the memory manager", MEMORY, parent, launch, end);
}

/// To give a copy of the capability in slot `cap`, with all its rights.
fn copy(cap: usize) -> (SlotRef, Give) {
    (slot(cap), Give::Copy(rights::ALL))
}

/// What the supervisor and the loader reach each other by, made before either. Its
/// fields are slots.
struct Between {
    /// The supervisor's endpoint, and the loader's notification.
    supervisor: usize,
    loader: usize,
    /// The loader's memory account; its control is in the next slot.
    account: usize,
}

/// Start the supervisor, made from memory of the root account, `account`,
/// which it gets as its own, with the memory manager's status and the machine's
/// devices, `holds`, and its share of `between`; its end is reported on `ends`.
fn start_supervisor(
    parent: &Parent,
    account: usize,
    holds: [usize; 2],
    between: &Between,
    ends: usize,
) {
    let memory = new_slot();
    account::allocate(account, SUPERVISOR_BITS, slot(memory))
        .expect("root task: memory for the supervisor");
    let parent = Parent {
        untyped: memory,
        ..*parent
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
            copy(root_slot::ASID_POOL),
            copy(status),
            copy(machine),
            copy(between.supervisor),
            (slot(between.loader), Give::Copy(rights::WRITE)),
            copy(between.account),
            copy(between.account + 1),
        ],
        bootstrap: SUPERVISOR_BOOTSTRAP,
        ..LAUNCH
    };
    let end = new_badged(ends, END_RIGHTS, SUPERVISOR_BADGE);
    start("the supervisor", SUPERVISOR, &parent, launch, end);
}

/// log2 of the memory that the loader's process is made from.
fn loader_bits() -> u8 {
    let size = LOADER.len() + LOADER_BOOTSTRAP.len() + LOADER_EXTRA;
    size.next_power_of_two().ilog2() as u8
}

/// Start the loader, made from memory of its account, with its share of `between`. Its
/// parent is the supervisor.
fn start_loader(parent: &Parent, between: &Between) {
    let memory = new_slot();
    account::allocate(between.account, loader_bits(), slot(memory))
        .expect("root task: memory for the loader");
    let parent = Parent {
        untyped: memory,
        ..*parent
    };

    const CLIENT: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;
    let loading = new_badged(between.supervisor, CLIENT, LOADING);
    // As the build numbers them (`tools/manifests`).
    let launch = Launch {
        // It gives components their priorities.
        max_priority: 255,
        cnode_radix: 8,
        stack_pages: 8,
        account: Some(between.account),
        imports: &[
            copy(loading),
            copy(between.loader),
            copy(root_slot::ASID_POOL),
        ],
        bootstrap: LOADER_BOOTSTRAP,
        ..LAUNCH
    };
    let end = new_badged(between.supervisor, CLIENT, LOADERS_PARENT);
    start("the loader", LOADER, &parent, launch, end);
}

/// Build a process from `image` as `launch` says, at the highest priority,
/// and start it. It reports its exit and its faults with the capability in slot `end`.
fn start(name: &str, image: &[u8], parent: &Parent, launch: Launch, end: usize) {
    let launch = Launch {
        priority: 255,
        parent_endpoint: Some(end),
        ..launch
    };

    // They keep the capabilities to the process.
    const SLOTS: usize = 16;
    let first = slots::alloc_range(SLOTS).expect("root task: slots for a process");
    let mut slots = Slots {
        next: first,
        end: first + SLOTS,
    };

    let process = loader::load(image, parent, &mut slots, &launch)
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
