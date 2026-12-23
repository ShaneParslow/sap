//! Devices: the device tree and device memory the kernel hands over, and
//! interrupts.
//!
//! The device used is the real-time clock of QEMU's `virt` machine (a
//! goldfish RTC), which can raise an alarm; on a machine without one, only the
//! device tree is checked.

use core::sync::atomic::{AtomicUsize, Ordering};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{attr, error, identify, object, rights, root_task};
use sap_rt::address::mapped;
use sap_rt::cnode::SlotRef;
use sap_rt::{interrupt, notification, println, sys, tcb, vspace};

use crate::support::{
    CNODE, RW, TCB, VSPACE, fails, make, make_many, map_tables, ok, slot, spawn, try_retype,
    untyped_at_least,
};

/// Where the device tree and the clock's registers are mapped.
const DEVICE_TREE_VA: usize = 0xa000_0000;
const CLOCK_VA: usize = 0xe000_0000;
/// Where the threads of `last_holder` have their stacks, 1 GiB each.
const SLEEPERS_VA: usize = 0x1_4000_0000;

const PAGE: usize = 4096;

/// The clock on QEMU's `virt` machine: the name it goes by in the device
/// tree, and its registers' physical address.
const CLOCK_NAME: &[u8] = b"google,goldfish-rtc\0";
const CLOCK_ADDRESS: usize = 0x10_1000;

/// The registers of one of the same machine's virtio devices, and what the
/// first of them reads ("virt").
const VIRTIO_ADDRESS: usize = 0x1000_8000;
const VIRTIO_MAGIC: u32 = 0x7472_6976;

/// The clock's registers, 32 bits each: nanoseconds since 1970, the low half
/// first, which latches the high one.
const TIME_LOW: usize = 0x00;
const TIME_HIGH: usize = 0x04;
/// When the alarm rings, the high half first: writing the low one sets it.
const ALARM_LOW: usize = 0x08;
const ALARM_HIGH: usize = 0x0c;
/// Whether a ringing alarm interrupts, and turning the interrupt off again.
const INTERRUPT_ENABLED: usize = 0x10;
const CLEAR_INTERRUPT: usize = 0x1c;

/// The clock's interrupt line.
pub const CLOCK_LINE: usize = 11;

/// Check the device tree the kernel hands over; then make a frame of the
/// clock's registers and use it, and try what device memory can't be used for.
pub fn registers(info: &BootInfo) {
    let parent = untyped_at_least(info, 16);
    let base = info.empty.start + 8;
    let tables = base;
    let frame = base + 4;
    let scratch = base + 5;
    let blocks = base + 8;

    make_many(parent, object::PAGE_TABLE, tables, 4);
    let has_clock = read_device_tree(info, tables);
    if !has_clock {
        ok("revoke", slot(parent).revoke());
        println!("device tree reaches user mode; no clock to test device memory with");
        return;
    }

    let (first, region) = device_region(info, CLOCK_ADDRESS);
    carve(first, region, CLOCK_ADDRESS, blocks, frame);
    let identity = ok("identify", slot(frame).identify());
    let flags = identity.flags;
    assert!(flags & identify::DEVICE != 0, "a device frame says so");

    // Only frames and smaller device memory can be made of it.
    let endpoint = try_retype(first, object::ENDPOINT, 0, scratch, 1);
    fails("an endpoint", endpoint, error::INVALID_ARGUMENT);
    let table = try_retype(first, object::PAGE_TABLE, 0, scratch, 1);
    fails("a page table", table, error::INVALID_ARGUMENT);

    // The clock goes on.
    map_tables(tables + 2, CLOCK_VA);
    let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
    ok("map the clock", map);
    let before = clock();
    while clock() == before {}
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
    let (first, region) = device_region(info, VIRTIO_ADDRESS);
    for _ in 0..2 {
        carve(first, region, VIRTIO_ADDRESS, blocks, frame);
        let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
        ok("map a virtio device", map);
        // SAFETY: the device's registers are mapped here; reading this one
        // has no effect.
        let magic = unsafe { mapped::<u32>(CLOCK_VA).read_volatile() };
        assert_eq!(magic, VIRTIO_MAGIC, "a virtio device's first register");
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

    make_many(parent, object::PAGE_TABLE, tables, 4);
    if !read_device_tree(info, tables) {
        ok("revoke", slot(parent).revoke());
        println!("no clock to test interrupts with");
        return;
    }
    let (first, region) = device_region(info, CLOCK_ADDRESS);
    carve(first, region, CLOCK_ADDRESS, blocks, frame);
    map_tables(tables + 2, CLOCK_VA);
    let map = vspace::map_frame(frame, VSPACE, CLOCK_VA, RW, attr::EXECUTE_NEVER);
    ok("map the clock", map);

    // One handler for a line, and only for lines there are.
    ok(
        "a handler",
        interrupt::make_handler(control, CLOCK_LINE, slot(handler)),
    );
    let second = interrupt::make_handler(control, CLOCK_LINE, slot(copy));
    fails("a second handler", second, error::REVOKE_FIRST);
    for line in [0, 1024, usize::MAX] {
        let missing = interrupt::make_handler(control, line, slot(copy));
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
    ring_in(20_000_000);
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
    let made = interrupt::make_handler(control, CLOCK_LINE, slot(handler));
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
        interrupt::make_handler(copy, CLOCK_LINE, slot(handler)),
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

/// How many threads learned that the notification they waited on is gone.
static WOKEN: AtomicUsize = AtomicUsize::new(0);

/// Wait on the notification at `ntfn` until that fails, count that, and
/// suspend itself (`me`).
extern "C" fn sleeper(ntfn: usize, me: usize, _: usize) -> ! {
    while notification::wait(ntfn).is_ok() {}
    WOKEN.fetch_add(1, Ordering::Relaxed);
    loop {
        let _ = tcb::suspend(me);
    }
}

/// A line's notification can outlive every capability user mode has to it, with
/// threads asleep on it. When the handler goes, by itself or with the CNode
/// it is in, the notification does too, and the threads wake.
pub fn last_holder(info: &BootInfo) {
    /// More than one step's work, so a deletion is interrupted.
    const SLEEPERS: usize = 9;
    const SLEEPER_SLOTS: usize = 6;
    const RADIX: usize = 4;
    let parent = untyped_at_least(info, 20);
    let base = info.empty.start + 8;
    let own = base;
    let handler = base + 1;
    let cnode = base + 2;
    let threads = base + 3;
    let control = root_task::slot::INTERRUPT_CONTROL;

    for in_cnode in [false, true] {
        WOKEN.store(0, Ordering::Relaxed);
        make(parent, object::NOTIFICATION, own);
        let made = interrupt::make_handler(control, CLOCK_LINE, slot(handler));
        ok("a handler", made);
        ok("set it", interrupt::set_notification(handler, own));
        for i in 0..SLEEPERS {
            let slots = threads + i * SLEEPER_SLOTS;
            spawn(
                parent,
                slots,
                SLEEPERS_VA + (i << 30),
                sleeper,
                [own, slots, 0],
            );
        }
        sys::yield_now();

        ok("delete the notification", slot(own).delete());
        sys::yield_now();
        assert_eq!(WOKEN.load(Ordering::Relaxed), 0, "the line keeps it");

        if in_cnode {
            let made = try_retype(parent, object::CNODE, RADIX, cnode, 1);
            ok("a CNode", made);
            let inner = SlotRef {
                root: cnode,
                index: 5,
                depth: RADIX,
            };
            ok("move the handler", inner.move_from(slot(handler)));
            ok("delete the CNode", slot(cnode).delete());
        } else {
            ok("delete the handler", slot(handler).delete());
        }
        sys::yield_now();
        assert_eq!(WOKEN.load(Ordering::Relaxed), SLEEPERS, "all of them wake");

        // The line is free again.
        let made = interrupt::make_handler(control, CLOCK_LINE, slot(handler));
        ok("another handler", made);
        ok("delete it", slot(handler).delete());
        ok("revoke", slot(parent).revoke());
    }
    println!("an interrupt line lets go of a notification others sleep on");
}

/// Make the clock's alarm ring in `delay` nanoseconds, and interrupt until it
/// is made `quiet`.
fn ring_in(delay: u64) {
    let time = clock() + delay;
    write_clock(INTERRUPT_ENABLED, 1);
    write_clock(ALARM_HIGH, (time >> 32) as u32);
    write_clock(ALARM_LOW, time as u32);
}

/// Make the clock's alarm ring at once.
fn ring_now() {
    ring_in(0);
}

/// Stop the clock's alarm.
fn quiet() {
    write_clock(CLEAR_INTERRUPT, 1);
}

/// The bits signalled to `ntfn`, once there are any; none if there are none
/// for a while, some hundred times as long as an interrupt takes.
fn wait_for(ntfn: usize) -> Option<usize> {
    let start = clock();
    while clock() - start < 20_000_000 {
        if let Some(bits) = ok("poll", notification::poll(ntfn)) {
            return Some(bits);
        }
        sys::yield_now();
    }
    None
}

/// Whether an interrupt signals `ntfn` within a while.
fn rings(ntfn: usize) -> bool {
    wait_for(ntfn).is_some()
}

/// Map the device tree, with the page tables `tables` and the one after, check
/// its header, and unmap it. Returns whether it has the clock.
fn read_device_tree(info: &BootInfo, tables: usize) -> bool {
    assert!(!info.device_tree.is_empty(), "no device tree");
    map_tables(tables, DEVICE_TREE_VA);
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
    let has_clock = blob
        .windows(CLOCK_NAME.len())
        .any(|name| name == CLOCK_NAME);

    for frame in frames {
        ok("unmap the device tree", vspace::unmap_frame(frame));
    }
    has_clock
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

/// The clock's time, in nanoseconds.
fn clock() -> u64 {
    let read = |register| {
        // SAFETY: the clock's registers are mapped here (`registers`), and
        // reading these has no other effect.
        unsafe { mapped::<u32>(CLOCK_VA + register).read_volatile() as u64 }
    };
    let low = read(TIME_LOW);
    read(TIME_HIGH) << 32 | low
}

/// Write one of the clock's registers.
fn write_clock(register: usize, value: u32) {
    // SAFETY: the clock's registers are mapped here (`interrupts`), and the
    // alarm's affect nothing but the alarm.
    unsafe { mapped::<u32>(CLOCK_VA + register).write_volatile(value) };
}
