//! Devices: the device tree and device memory the kernel hands over, and
//! interrupts.
//!
//! The device used is a real-time clock, which can raise an alarm: each architecture has
//! those of its machines (`riscv`, `arm`), and the device tree says which is there
//! (`Clock`). On a machine without one, only the device tree is checked.

#[cfg(target_arch = "arm")]
#[path = "devices/arm/mod.rs"]
mod machine;
#[cfg(target_arch = "riscv64")]
#[path = "devices/riscv.rs"]
mod machine;

pub use machine::{A_LINE, UNUSED_LINE};
use machine::{CLOCKS, NO_LINES, VIRTIO_ADDRESS};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{attr, error, identify, object, rights, root_task};
use sap_rt::address::mapped;
use sap_rt::{interrupt, notification, println, sys, tcb, vspace};

use crate::support::{
    CNODE, RW, VSPACE, addresses, fails, make, make_many, map_table, ok, slot, try_retype,
    untyped_at_least,
};

/// Where the device tree and the clock's registers are mapped.
const DEVICE_TREE_VA: usize = addresses(0);
const CLOCK_VA: usize = addresses(1);

const PAGE: usize = 4096;

/// What the first register of a virtio device reads ("virt").
const VIRTIO_MAGIC: u32 = 0x7472_6976;

/// A real-time clock with an alarm, and how to use it once its registers are mapped at
/// `CLOCK_VA`.
struct Clock {
    /// The name it goes by in the device tree, its registers' physical address, and its
    /// interrupt line.
    name: &'static [u8],
    address: usize,
    line: usize,
    /// Have it run, if it may not yet.
    start: fn(),
    /// The time, in the clock's own units, never 0.
    time: fn() -> u64,
    /// Make the alarm ring at once, and interrupt until it is made `quiet`.
    ring_now: fn(),
    /// The same in a moment, long enough to go to sleep before.
    ring_soon: fn(),
    /// Stop the alarm.
    quiet: fn(),
}

/// What the device tree has, of what is tested here.
struct Found {
    clock: Option<&'static Clock>,
    has_virtio: bool,
}

/// Check the device tree the kernel hands over; then make a frame of the
/// clock's registers and use it, and try what device memory can't be used for.
pub fn registers(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 8;
    let tables = base;
    let frame = base + 4;
    let scratch = base + 5;
    let blocks = base + 8;

    make_many(parent, object::PAGE_TABLE, tables, 2);
    let found = read_device_tree(info, tables);
    let Some(clock) = found.clock else {
        ok("revoke", slot(parent).revoke());
        println!("device tree reaches user mode");
        println!("missing device: a clock, to test device memory with");
        return;
    };

    let (first, region) = device_region(info, clock.address);
    let page = clock.address / PAGE * PAGE;
    carve(first, region, page, blocks, frame);
    let identity = ok("identify", slot(frame).identify());
    let flags = identity.flags;
    assert!(flags & identify::DEVICE != 0, "a device frame says so");

    // Only frames and smaller device memory can be made of it.
    let endpoint = try_retype(first, object::ENDPOINT, 0, scratch, 1);
    fails("an endpoint", endpoint, error::INVALID_ARGUMENT);
    let table = try_retype(first, object::PAGE_TABLE, 0, scratch, 1);
    fails("a page table", table, error::INVALID_ARGUMENT);

    // The clock goes on.
    map_table(tables + 1, CLOCK_VA);
    let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
    ok("map the clock", map);
    (clock.start)();
    let before = (clock.time)();
    while (clock.time)() == before {}
    assert!(before > 0, "the clock says 1970");

    // The kernel can't reach device memory, so it is no IPC buffer.
    make(parent, object::TCB, scratch);
    let buffer = Some((frame, CLOCK_VA));
    let configured = tcb::configure(scratch, CNODE, VSPACE, buffer);
    fails("an IPC buffer", configured, error::INVALID_CAPABILITY);
    // Nor is a page this program may only read, as the kernel would write it.
    let read_only = Some((info.device_tree.start, DEVICE_TREE_VA));
    let configured = tcb::configure(scratch, CNODE, VSPACE, read_only);
    fails("a read-only one", configured, error::INVALID_CAPABILITY);

    // A page in the middle of a larger region, twice: device memory is
    // reset when nothing is left of it, like any other.
    ok("revoke the clock", slot(first).revoke());
    let (address, is_virtio) = match found.has_virtio {
        true => (VIRTIO_ADDRESS, true),
        false => (page, false),
    };
    let (first, region) = device_region(info, address);
    for _ in 0..2 {
        carve(first, region, address, blocks, frame);
        let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
        ok("map the device", map);
        if is_virtio {
            // SAFETY: the device's registers are mapped here; reading this one
            // has no effect.
            let magic = unsafe { mapped::<u32>(CLOCK_VA).read_volatile() };
            assert_eq!(magic, VIRTIO_MAGIC, "a virtio device's first register");
        } else {
            assert!((clock.time)() >= before, "the clock goes on");
        }
        ok("revoke the region", slot(first).revoke());
    }

    ok("revoke", slot(parent).revoke());
    println!("device tree and device memory reach user mode");
}

/// Receive the clock's alarms as signals: how a line is given to a driver, how
/// often it interrupts, and what taking the driver's capabilities away does.
pub fn interrupts(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 8;
    let tables = base;
    let frame = base + 4;
    let handler = base + 5;
    let copy = base + 6;
    let own = base + 7;
    let badged = base + 8;
    let memory = base + 9;
    let blocks = base + 12;
    let control = root_task::slot::INTERRUPT_CONTROL;

    make_many(parent, object::PAGE_TABLE, tables, 2);
    let Some(clock) = read_device_tree(info, tables).clock else {
        ok("revoke", slot(parent).revoke());
        println!("missing device: a clock, to test interrupts with");
        return;
    };
    let (line, ring_now, quiet) = (clock.line, clock.ring_now, clock.quiet);
    let (first, region) = device_region(info, clock.address);
    carve(first, region, clock.address / PAGE * PAGE, blocks, frame);
    map_table(tables + 1, CLOCK_VA);
    let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
    ok("map the clock", map);
    (clock.start)();

    // Some hundred times as long as an interrupt takes.
    let a_while = info.timer_hz / 50;
    let wait_for = |ntfn| wait_for(ntfn, a_while);
    let rings = |ntfn| wait_for(ntfn).is_some();

    // One handler for a line, and only for lines there are.
    ok(
        "a handler",
        interrupt::make_handler(control, line, slot(handler)),
    );
    let second = interrupt::make_handler(control, line, slot(copy));
    fails("a second handler", second, error::REVOKE_FIRST);
    for none in NO_LINES {
        let missing = interrupt::make_handler(control, none, slot(copy));
        fails("a line that doesn't exist", missing, error::RANGE_ERROR);
    }

    // The notification is in memory of its own, to revoke it with.
    let carved = try_retype(parent, object::UNTYPED, 12, memory, 1);
    ok("memory for the notification", carved);
    make(memory, object::NOTIFICATION, own);
    let badge = slot(badged).mint_from(slot(own), rights::WRITE, 0b100);
    ok("badge", badge);
    let read_only = slot(copy).copy_from(slot(own), rights::READ);
    ok("a capability that can't signal", read_only);
    let refused = interrupt::set_notification(handler, copy);
    fails("set it", refused, error::INVALID_CAPABILITY);
    ok("delete it", slot(copy).delete());

    // A line is off until it is acknowledged; the alarm then arrives.
    ring_now();
    let set = interrupt::set_notification(handler, badged);
    ok("set the notification", set);
    assert!(!rings(own), "an interrupt before the line was on");
    ok("acknowledge", interrupt::acknowledge(handler));
    assert_eq!(wait_for(own), Some(0b100), "the alarm, with the badge");

    // One interrupt until it is acknowledged, though the clock rings again;
    // and then none once the clock is quiet.
    ring_now();
    assert!(!rings(own), "an interrupt before the acknowledgement");
    ok("acknowledge", interrupt::acknowledge(handler));
    assert_eq!(wait_for(own), Some(0b100), "the alarm rang meanwhile");
    quiet();
    ok("acknowledge", interrupt::acknowledge(handler));
    assert!(!rings(own), "an interrupt from a quiet clock");

    // A program can sleep until one comes.
    (clock.ring_soon)();
    let bits = ok("sleep", notification::wait(own));
    assert_eq!(bits, 0b100, "the alarm wakes this thread");
    quiet();
    ok("acknowledge", interrupt::acknowledge(handler));

    // Revoking the badge the kernel got revokes its copy: an interrupt then
    // signals nobody, and the line waits for a driver again.
    ok("revoke the badge", slot(badged).revoke());
    ring_now();
    assert!(!rings(own), "an interrupt through a revoked capability");
    ok("acknowledge", interrupt::acknowledge(handler));
    ring_now();
    assert!(!rings(own), "an interrupt nobody receives");
    let set = interrupt::set_notification(handler, badged);
    ok("set it again", set);
    ok("acknowledge", interrupt::acknowledge(handler));
    assert_eq!(wait_for(own), Some(0b100), "the line works again");

    // The notification's memory goes, with an interrupt unacknowledged; then
    // the handler. A new handler gets the line as new.
    ok("revoke its memory", slot(memory).revoke());
    ok("acknowledge", interrupt::acknowledge(handler));
    ok("delete the handler", slot(handler).delete());
    let made = interrupt::make_handler(control, line, slot(handler));
    ok("a new one", made);
    make(memory, object::NOTIFICATION, own);
    let set = interrupt::set_notification(handler, own);
    ok("set the notification", set);
    ring_now();
    assert!(!rings(own), "an interrupt before the new handler is ready");
    ok("acknowledge", interrupt::acknowledge(handler));
    assert_eq!(wait_for(own), Some(0), "the alarm, without a badge");

    // The handler goes while it is the last to hold the notification, and an
    // interrupt is unacknowledged; and with it, what was made by a copy of the
    // control capability.
    ok("delete the notification", slot(own).delete());
    ok("delete the handler", slot(handler).delete());
    ok(
        "copy the control",
        slot(copy).copy_from(slot(control), rights::ALL),
    );
    ok(
        "a handler from it",
        interrupt::make_handler(copy, line, slot(handler)),
    );
    ok("revoke the copy", slot(copy).revoke());
    fails(
        "the handler is gone",
        interrupt::acknowledge(handler),
        error::FAILED_LOOKUP,
    );
    ok("delete the copy", slot(copy).delete());

    quiet();
    ok("revoke the region", slot(first).revoke());
    ok("revoke", slot(parent).revoke());
    println!("interrupts reach the notification their driver chose");
}

/// The bits signalled to `ntfn`, once there are any; none if there are none within
/// `time`.
fn wait_for(ntfn: usize, time: u64) -> Option<u64> {
    let start = sys::time();
    while sys::time() - start < time {
        if let Some(bits) = ok("poll", notification::poll(ntfn)) {
            return Some(bits);
        }
        sys::yield_now();
    }
    None
}

/// Map the device tree, with the page table `table`, check its header, and
/// unmap it.
fn read_device_tree(info: &BootInfo, table: usize) -> Found {
    assert!(!info.device_tree.is_empty(), "no device tree");
    map_table(table, DEVICE_TREE_VA);
    let frames = info.device_tree.start..info.device_tree.end;
    for (i, frame) in frames.clone().enumerate() {
        let va = DEVICE_TREE_VA + i * PAGE;
        let writable = vspace::map_frame(frame, VSPACE, va, rights::WRITE, 0);
        fails("map it writable", writable, error::INVALID_ARGUMENT);
        let map = vspace::map_frame(frame, VSPACE, va, rights::READ, attr::EXECUTE_NEVER);
        ok("map the device tree", map);
    }

    let start = mapped::<u8>(DEVICE_TREE_VA + info.device_tree_offset);
    // SAFETY: the kernel says so many bytes are in these frames, mapped above
    // for as long as the slice is used; nothing writes them.
    let blob = unsafe { core::slice::from_raw_parts(start, info.device_tree_size) };
    let word = |at: usize| u32::from_be_bytes(blob[at..at + 4].try_into().unwrap());
    assert_eq!(word(0), 0xd00d_feed, "the device tree's magic number");
    assert_eq!(word(4) as usize, blob.len(), "the device tree's size");
    let has = |name: &[u8]| blob.windows(name.len()).any(|part| part == name);
    let found = Found {
        clock: CLOCKS.iter().find(|clock| has(clock.name)),
        has_virtio: has(b"virtio,mmio\0"),
    };

    for frame in frames {
        ok("unmap the device tree", vspace::unmap_frame(frame));
    }
    found
}

/// The region of device memory that has physical `address`: its capability,
/// and its place and size.
fn device_region(info: &BootInfo, address: usize) -> (usize, (usize, u8)) {
    (info.untyped.start..info.untyped.end)
        .zip(&info.untyped_list)
        .filter(|(_, region)| region.is_device != 0)
        .map(|(cptr, region)| (cptr, (region.paddr, region.size_bits)))
        .find(|&(_, (start, bits))| (start..start + (1 << bits)).contains(&address))
        .expect("no device memory at the clock")
}

/// Make the 4 KiB frame at physical `address`, in slot `frame`, from the
/// untyped memory `from`, whose place and size are `region`: halve it, and
/// the half that has the address, down to a page. The halves go in the
/// slots from `blocks` on.
fn carve(from: usize, region: (usize, u8), address: usize, blocks: usize, frame: usize) {
    let (mut from, (mut start, mut bits)) = (from, region);
    let mut next = blocks;
    while bits > 12 {
        bits -= 1;
        let halves = try_retype(from, object::UNTYPED, bits as usize, next, 2);
        ok("halve device memory", halves);
        let upper = address >= start + (1 << bits);
        from = next + upper as usize;
        start += (upper as usize) << bits;
        next += 2;
    }
    make(from, object::FRAME_4K, frame);
}

/// Read one of the clock's registers, whose page is mapped at `CLOCK_VA`.
fn read_clock(register: usize) -> u32 {
    // SAFETY: the clock's registers are mapped here (`registers`, `interrupts`), and
    // reading these has no other effect.
    unsafe { mapped::<u32>(CLOCK_VA + register).read_volatile() }
}

/// Write one of the clock's registers.
fn write_clock(register: usize, value: u32) {
    // SAFETY: the clock's registers are mapped here (`interrupts`), and the
    // alarm's affect nothing but the alarm.
    unsafe { mapped::<u32>(CLOCK_VA + register).write_volatile(value) };
}
