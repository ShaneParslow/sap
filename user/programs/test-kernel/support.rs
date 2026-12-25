//! What the tests share: naming slots, checking results, making objects,
//! and starting threads.

use core::fmt::Debug;

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{attr, object, reg, rights, root_task};
use sap_rt::sys::Error;
use sap_rt::{tcb, untyped, vspace};

pub use sap_rt::slots::slot;

/// This address space.
pub const VSPACE: usize = root_task::slot::VSPACE;

/// This thread.
pub const TCB: usize = root_task::slot::TCB;

/// The root CNode.
pub const CNODE: usize = root_task::slot::CNODE;

/// Whether the kernel runs the audit (`cargo run --features audit`), whose
/// ledger holds 2^15 objects and which checks the whole kernel at every
/// return to user: tests that make many objects make fewer under it.
pub const AUDIT: bool = option_env!("SAP_KERNEL_AUDIT").is_some();

/// Rights for an ordinary writable mapping.
pub const RW: usize = rights::READ | rights::WRITE;

/// A thread's entry point, with its three start arguments.
pub type Entry = extern "C" fn(usize, usize, usize) -> !;

/// The value of `result`, which must have succeeded.
#[track_caller]
pub fn ok<T>(what: &str, result: Result<T, Error>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what}: failed with error {}", error.0),
    }
}

/// Check that `result` failed with error `code`.
#[track_caller]
pub fn fails<T: Debug>(what: &str, result: Result<T, Error>, code: usize) {
    match result {
        Err(error) if error.0 == code => {}
        Err(error) => panic!("{what}: failed with error {}, wanted {code}", error.0),
        Ok(value) => panic!("{what}: succeeded with {value:?}, wanted error {code}"),
    }
}

/// The first untyped region of at least `2^bits` bytes.
#[track_caller]
pub fn untyped_at_least(info: &BootInfo, bits: u8) -> usize {
    (info.untyped.start..info.untyped.end)
        .zip(&info.untyped_list)
        .find(|&(_, region)| region.size_bits >= bits && region.is_device == 0)
        .map(|(cptr, _)| cptr)
        .unwrap_or_else(|| panic!("no untyped region of 2^{bits} bytes"))
}

/// Retype `count` objects from `parent` into the root CNode from `dest` on.
pub fn try_retype(
    parent: usize,
    object_type: usize,
    size_bits: usize,
    dest: usize,
    count: usize,
) -> Result<(), Error> {
    untyped::retype(parent, object_type, size_bits, slot(dest), count)
}

/// Make `count` fixed-size objects from `parent`, from slot `dest` on.
#[track_caller]
pub fn make_many(parent: usize, object_type: usize, dest: usize, count: usize) {
    ok("retype", try_retype(parent, object_type, 0, dest, count));
}

/// Make one fixed-size object from `parent` in slot `dest`.
#[track_caller]
pub fn make(parent: usize, object_type: usize, dest: usize) {
    make_many(parent, object_type, dest, 1);
}

/// The start of the `k`th 2 MiB of addresses for tests to map things at, in this address
/// space or one they make. In this one nothing is there, not even the last page table,
/// but the one above that is: the same gigabyte has this program's image.
pub const fn addresses(k: usize) -> usize {
    0x1000_0000 + k * 0x20_0000
}

/// Map `table` for the 2 MiB (`addresses`) at `va` in this address space.
#[track_caller]
pub fn map_table(table: usize, va: usize) {
    ok("map table", vspace::map_page_table(table, VSPACE, va));
}

/// Map `frame` read-write and not executable at `va` in this address space.
#[track_caller]
pub fn map_data(frame: usize, va: usize) {
    let mapped = vspace::map_frame(frame, VSPACE, va, RW, attr::EXECUTE_NEVER);
    ok("map frame", mapped);
}

/// How many slots `spawn` uses.
pub const SPAWN_SLOTS: usize = 4;

/// Make a thread in this address space at `entry(args)`, with a 4 KiB stack
/// and an IPC buffer in the unused 2 MiB (`addresses`) at `va`. Uses
/// `SPAWN_SLOTS` slots from `slots` and memory from `parent`. Returns the TCB's
/// slot, the first. The thread starts at once if `start` is true.
#[track_caller]
pub fn spawn_with(
    parent: usize,
    slots: usize,
    va: usize,
    entry: Entry,
    args: [usize; 3],
    start: bool,
) -> usize {
    let thread = slots;
    let table = slots + 1;
    let stack = slots + 2;
    let buffer = slots + 3;
    let buffer_va = va + 0x2000;

    make(parent, object::TCB, thread);
    make(parent, object::PAGE_TABLE, table);
    make_many(parent, object::FRAME_4K, stack, 2);

    map_table(table, va);
    map_data(stack, va);
    map_data(buffer, buffer_va);

    let configured = tcb::configure(thread, CNODE, VSPACE, Some((buffer, buffer_va)));
    ok("configure", configured);
    ok("priority", tcb::set_priority(thread, TCB, 255));

    let mut regs = [0; reg::COUNT];
    regs[reg::PC] = (entry as *const ()).addr();
    regs[reg::SP] = va + 0x1000;
    regs[reg::TP] = buffer_va;
    regs[reg::A0..reg::A0 + 3].copy_from_slice(&args);
    ok("registers", tcb::write_registers(thread, start, &regs));

    thread
}

/// `spawn_with`, starting the thread at once.
#[track_caller]
pub fn spawn(parent: usize, slots: usize, va: usize, entry: Entry, args: [usize; 3]) -> usize {
    spawn_with(parent, slots, va, entry, args, true)
}

/// Fault: run an instruction that no machine has. If the fault is answered, the thread
/// goes on, and the instruction runs again.
pub fn illegal_instruction() {
    #[cfg(target_arch = "arm")]
    // SAFETY: undefined for good; the thread changes nothing by it.
    unsafe {
        core::arch::asm!("udf #0", options(nostack))
    };
    #[cfg(target_arch = "riscv64")]
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("unimp", options(nostack))
    };
}
