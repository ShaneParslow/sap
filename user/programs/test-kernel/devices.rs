//! Devices: the device tree and device memory the kernel hands over.
//!
//! The device used is the real-time clock of QEMU's `virt` machine (a
//! goldfish RTC); on a machine without one, only the device tree is checked.

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{attr, error, identify, object, rights};
use sap_rt::address::mapped;
use sap_rt::{println, tcb, vspace};

use crate::support::{
    CNODE, RW, TCB, VSPACE, fails, make, make_many, map_tables, ok, slot, try_retype,
    untyped_at_least,
};

/// Where the device tree and the clock's registers are mapped.
const DEVICE_TREE_VA: usize = 0xa000_0000;
const CLOCK_VA: usize = 0xe000_0000;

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
