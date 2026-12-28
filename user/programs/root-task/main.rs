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

use sap_interfaces::component_capnp::SERVICE_PRIORITY;
use sap_interfaces::loader_capnp::{LOADERS_PARENT, LOADING};
use sap_interfaces::memory_capnp::{MEMORY_STATUS, ROOT_ACCOUNT};
use sap_loader::{self as loader, Give, LAUNCH, Launch, Parent, Slots};
use sap_process::{parent, startup_flags};
use sap_rt::abi::root_task::{BootInfo, UntypedDesc, slot as root_slot};
use sap_rt::abi::syscall::halt;
use sap_rt::abi::{fault, object, rights};
use sap_rt::address::mapped;
use sap_rt::addresses::Addresses;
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

/// log2 of the untyped memory that the root task has for itself.
const OWN_BITS: usize = 21;
/// log2 of the untyped memory the memory manager is made from, and of the
/// part of it the manager gets for its heap.
const MEMORY_BITS: usize = 22;
const MEMORY_SPARE_BITS: usize = 20;
/// log2 of the memory the supervisor's process is made from.
const SUPERVISOR_BITS: u8 = process_bits(SUPERVISOR, SUPERVISOR_BOOTSTRAP);
/// The same for the loader's, which is mostly its bootstrap message's; and what its
/// account has at least, for its heap too.
const LOADER_BITS: u8 = process_bits(LOADER, LOADER_BOOTSTRAP);
const LOADER_MEMORY: u64 = (1 << LOADER_BITS) + (2 << 20);

/// log2 of the memory for a process with `image` and `bootstrap`: they, and half a MiB
/// for its CNode, stack and page tables.
const fn process_bits(image: &[u8], bootstrap: &[u8]) -> u8 {
    let bytes = image.len() + bootstrap.len() + (512 << 10);
    bytes.next_power_of_two().trailing_zeros() as u8
}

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

    // For itself, a part of the smallest region that will do, and one for making the memory
    // manager, which gets all the rest.
    let own_from = smallest_region(info, OWN_BITS, None);
    let manager_from = smallest_region(info, MEMORY_BITS, Some(own_from.0));
    let first = info.empty.start;
    let (own, first_of_manager) = split(own_from, OWN_BITS, first);
    let (for_manager, empty) = split(manager_from, MEMORY_BITS, first_of_manager);
    runtime::start(Resources {
        cnode_radix: info.cnode_radix,
        slots: empty..info.empty.end,
        memory: Memory::Untyped(own),
        addresses: info.addresses.start..info.addresses.end,
    });
    // For filling the pages of the processes it starts.
    let scratch = Addresses::new(1).expect("root task: an address");

    let ends = new_object(own, object::ENDPOINT, 0);
    let parent = Parent {
        cnode: root_slot::CNODE,
        vspace: root_slot::VSPACE,
        asid_pool: root_slot::ASID_POOL,
        authority: root_slot::TCB,
        untyped: own,
        scratch: scratch.start(),
        user_end: info.user_end,
        timer_hz: info.timer_hz,
        cpus: info.cpus,
        flags: if info.cheri != 0 {
            startup_flags::CHERI
        } else {
            0
        },
    };

    let ram: Vec<usize> = regions(info)
        .map(|(cap, _)| cap)
        .filter(|&cap| cap != own_from.0 && cap != manager_from.0)
        // The other half of each that was split.
        .chain((first + 1..empty).step_by(2))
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
    let machine = machine::make(info, own, account);

    // What the supervisor and the loader reach each other by.
    let between = Between {
        supervisor: new_object(own, object::ENDPOINT, 0),
        loader: new_object(own, object::NOTIFICATION, 0),
        account: slots::alloc_range(2).expect("root task: slots for an account"),
    };
    // More threads, if programs come from sources that don't answer (`loader/pool.rs`).
    let usage = account::usage(account).expect("root task: the root account");
    let made = account::child(account, LOADER_MEMORY, usage.limit, slot(between.account));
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
/// `except`: its slot, and log2 of its size.
fn smallest_region(info: &BootInfo, bits: usize, except: Option<usize>) -> (usize, usize) {
    regions(info)
        .map(|(cap, region)| (cap, region.size_bits as usize))
        .filter(|&(cap, size)| size >= bits && Some(cap) != except)
        .min_by_key(|&(_, size)| size)
        .unwrap_or_else(|| panic!("root task: no untyped region of 2^{bits} bytes"))
}

/// Halve the region in slot `region.0`, of 2^`region.1` bytes, until one half has 2^`bits`:
/// that one, or the whole if it has as many, and the first slot that is empty then.
///
/// The halves go to the slots from `empty` on, in pairs, of which the first is halved again,
/// or the result, and the second is left over.
fn split(region: (usize, usize), bits: usize, mut empty: usize) -> (usize, usize) {
    let (mut part, size) = region;
    for half in (bits..size).rev() {
        let halved = untyped::retype(part, object::UNTYPED, half, slot(empty), 2);
        halved.expect("root task: halve a region");
        part = empty;
        empty += 2;
    }
    (part, empty)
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
        priority: 255,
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
        priority: 255,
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

/// Start the loader, made from memory of its account, with its share of `between`. Its
/// parent is the supervisor.
fn start_loader(parent: &Parent, between: &Between) {
    let memory = new_slot();
    account::allocate(between.account, LOADER_BITS, slot(memory))
        .expect("root task: memory for the loader");
    let parent = Parent {
        untyped: memory,
        ..*parent
    };

    const CLIENT: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;
    let loading = new_badged(between.supervisor, CLIENT, LOADING);
    // As the build numbers them (`tools/manifests`).
    let launch = Launch {
        // It copies and hashes whole images, which drivers mustn't wait for.
        priority: SERVICE_PRIORITY as usize,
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

/// Build a process from `image` as `launch` says, and start it. It reports its exit and
/// its faults with the capability in slot `end`.
fn start(name: &str, image: &[u8], parent: &Parent, launch: Launch, end: usize) {
    let launch = Launch {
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

/// Wait on `ends` for the memory manager or the supervisor to end, and then end what the
/// machine does: as the supervisor's exit code says (`halt`), or else as a failure.
fn wait(ends: usize, reply: usize) -> ! {
    let mut words = [0; fault::LENGTH];
    let message = endpoint::recv(ends, reply, &mut words).expect("root task: receive");
    let name = match message.badge {
        MEMORY_BADGE => "the memory manager",
        _ => "the supervisor",
    };

    if message.info.label() == parent::EXIT {
        println!("root task: {name} exited with code {}", words[0]);
        let how = match message.badge {
            SUPERVISOR_BADGE => words[0] as usize,
            _ => halt::FAILURE,
        };
        print::halt(how);
    }
    println!(
        "root task: {name} faulted at pc {:#x}, address {:#x}, cause {}",
        words[fault::PC],
        words[fault::ADDRESS],
        words[fault::CAUSE]
    );
    print::halt(halt::FAILURE)
}
