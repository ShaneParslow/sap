//! Address spaces: mapping frames and page tables, and past the caches; memory reused after
//! a revoke starts out zero.

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{attr, error, identify, object, rights, root_task};
use sap_rt::address::mapped;
use sap_rt::{println, vspace};

use crate::support::{
    RW, VSPACE, addresses, fails, make, make_many, map_data, map_table, ok, slot, try_retype,
    untyped_at_least,
};

/// The size of the smallest frame.
const PAGE: usize = 4096;

/// A value written through one mapping and read back through others.
const VALUE: u64 = 0x5a9_cafe;

/// The type and flags of the capability in slot `index`.
fn identified(index: usize) -> Result<(usize, usize), usize> {
    let identity = slot(index).identify().map_err(|e| e.0)?;
    Ok((identity.object_type, identity.flags))
}

/// Map page tables and frames into this address space and a new one, read
/// and write through the mappings, and check the misuse errors.
pub fn mapping(info: &BootInfo) {
    let base = info.empty.start + 32;
    let parent = untyped_at_least(info, 22);
    let big = base;
    let table = base + 1;
    let spare = base + 2;
    let f1 = base + 3;
    let f2 = base + 4;
    let copy = base + 5;

    // Two page tables, two 4 KiB frames and a 2 MiB frame. The 2 MiB frame
    // goes first so it is aligned at the start of the region.
    make(parent, object::FRAME_2M, big);
    make_many(parent, object::PAGE_TABLE, table, 2);
    make_many(parent, object::FRAME_4K, f1, 2);

    let va = addresses(0);
    let map = |frame, at| vspace::map_frame(frame, VSPACE, at, RW, attr::EXECUTE_NEVER);

    fails("frame without tables", map(f1, va), error::FAILED_LOOKUP);
    ok("map the table", vspace::map_page_table(table, VSPACE, va));
    let every_level = vspace::map_page_table(spare, VSPACE, va);
    fails("every level has a table", every_level, error::DELETE_FIRST);
    ok("map frame", map(f1, va));

    // Misuse: one mapping per capability, no overlap, alignment, user
    // addresses only, no write-only pages.
    let twice = map(f1, va + 0x1000);
    fails("map frame twice", twice, error::INVALID_CAPABILITY);
    fails("map over a mapping", map(f2, va), error::DELETE_FIRST);
    fails("unaligned", map(f2, va + 1), error::ALIGNMENT_ERROR);
    let past_the_end = map(f2, info.user_end);
    fails("kernel address", past_the_end, error::INVALID_ARGUMENT);
    let in_kernel = map(f2, usize::MAX - 0xfff);
    fails("the last page", in_kernel, error::INVALID_ARGUMENT);
    let write_only = vspace::map_frame(f2, VSPACE, va + 0x1000, rights::WRITE, 0);
    fails("write-only", write_only, error::INVALID_ARGUMENT);

    // Write through the mapping, move the frame to another address
    // read-only, and read the value back there.
    // SAFETY: the frame was just mapped read-write at va.
    unsafe { mapped::<u64>(va).write_volatile(VALUE) };
    ok("unmap frame", vspace::unmap_frame(f1));
    let read_only = vspace::map_frame(f1, VSPACE, va + 0x3000, rights::READ, attr::EXECUTE_NEVER);
    ok("remap read-only", read_only);
    // SAFETY: mapped read-only at va + 0x3000.
    let back = unsafe { mapped::<u64>(va + 0x3000).read_volatile() };
    assert_eq!(back, VALUE, "value didn't survive remapping");

    identifying(parent, big, table, f1, copy);

    // A 2 MiB frame needs no table of the last level.
    let big_va = addresses(1);
    ok("map 2 MiB frame", map(big, big_va));
    // SAFETY: mapped read-write.
    unsafe { mapped::<u64>(big_va + 0x1f_fff8).write_volatile(7) };
    let address = ok("frame address", vspace::frame_address(big));
    let region = info.untyped_list[parent - info.untyped.start].paddr;
    assert!(
        address == region,
        "2 MiB frame at {address:#x}, region at {region:#x}"
    );

    // A new address space: an unmapped page table becomes a root with an
    // ASID, and mappings go into it without touching this one.
    let root = base + 6;
    let new_l1 = base + 7;
    let new_l0 = base + 8;
    make_many(parent, object::PAGE_TABLE, root, 3);
    let non_root = vspace::map_page_table(new_l1, root, va);
    fails("map into non-root", non_root, error::INVALID_CAPABILITY);

    let assigned = vspace::assign_asid(root_task::slot::ASID_POOL, root);
    ok("assign asid", assigned);
    let twice = vspace::assign_asid(root_task::slot::ASID_POOL, root);
    fails("assign twice", twice, error::INVALID_CAPABILITY);

    // It has no tables yet: it needs one for each level.
    for (table, what) in [(new_l1, "without tables"), (new_l0, "without the last one")] {
        let frame = vspace::map_frame(f2, root, va, RW, 0);
        fails(what, frame, error::FAILED_LOOKUP);
        let mapped = vspace::map_page_table(table, root, va);
        ok("map table in new space", mapped);
    }
    let frame = vspace::map_frame(f2, root, va, RW, 0);
    ok("map frame in new space", frame);

    // Unmapping a page table detaches what is mapped through it: the frame
    // mapped through it must be unmapped and can't be mapped again until a
    // table is back.
    ok("unmap the table", vspace::unmap_page_table(table));
    ok("unmap frame", vspace::unmap_frame(f1));
    let no_table = vspace::map_frame(f1, VSPACE, va, RW, 0);
    fails("needs the table again", no_table, error::FAILED_LOOKUP);

    let spare_mapped = vspace::map_page_table(spare, VSPACE, va);
    ok("map the spare table", spare_mapped);
    let remapped = vspace::map_frame(f1, VSPACE, va, rights::READ, attr::EXECUTE_NEVER);
    ok("map frame again", remapped);
    // SAFETY: mapped read-only; a fresh table, the same frame.
    let again = unsafe { mapped::<u64>(va).read_volatile() };
    assert_eq!(again, VALUE, "value didn't survive a new table");

    // Revoking the region deletes every object: frames and tables are
    // unmapped, and the new address space's ASID is freed.
    ok("revoke", slot(parent).revoke());
    println!("page tables, frames, ASIDs and unmapping behave");
}

/// Identifying capabilities without invoking them: the type, whether the
/// capability is the only one to its object (copies, including the one a
/// thread keeps of its IPC buffer, make it shared), whether it is mapped, and
/// whether others were derived from it. `f1` and `table` are mapped, `big`
/// isn't, and `copy` is a free slot.
fn identifying(parent: usize, big: usize, table: usize, f1: usize, copy: usize) {
    let exclusive = identify::EXCLUSIVE;
    let is_mapped = identify::MAPPED;
    let has_children = identify::HAS_CHILDREN;
    let frame = object::FRAME_4K;

    let only = Ok((frame, exclusive | is_mapped));
    assert_eq!(identified(f1), only, "a mapped frame with one capability");

    ok("copy a frame", slot(copy).copy_from(slot(f1), rights::ALL));
    assert_eq!(
        identified(f1),
        Ok((frame, is_mapped | has_children)),
        "a copied frame isn't exclusive"
    );
    assert_eq!(
        identified(copy),
        Ok((frame, 0)),
        "nor is its copy, which starts unmapped"
    );

    ok("delete the copy", slot(copy).delete());
    assert_eq!(identified(f1), only, "exclusive again");

    let buffer = identified(root_task::slot::IPC_BUFFER);
    assert_eq!(
        buffer,
        Ok((frame, is_mapped | has_children)),
        "the TCB holds a copy of the IPC buffer"
    );

    let mapped = Ok((object::PAGE_TABLE, exclusive | is_mapped));
    assert_eq!(identified(table), mapped, "a mapped page table");
    let unmapped = Ok((object::FRAME_2M, exclusive));
    assert_eq!(identified(big), unmapped, "an unmapped 2 MiB frame");

    let pool = identified(root_task::slot::ASID_POOL).map(|i| i.0);
    assert_eq!(pool, Ok(object::ASID_POOL), "the ASID pool");
    let region = Ok((object::UNTYPED, has_children));
    assert_eq!(
        identified(parent),
        region,
        "untyped memory is never exclusive"
    );
    assert_eq!(identified(copy), Err(error::FAILED_LOOKUP), "an empty slot");
}

/// Frames in the region `reuse` fills, and the address they are mapped at.
const REUSED_FRAMES: usize = 16;
const REUSED_VA: usize = addresses(0);

/// Make `count` frames from `region` into the slots from `frames` on, and
/// map them one after another from `REUSED_VA`. Returns the words they
/// hold, through the mapping.
fn mapped_frames(region: usize, frames: usize, count: usize) -> &'static mut [u64] {
    ok(
        "frames",
        try_retype(region, object::FRAME_4K, 0, frames, count),
    );
    for i in 0..count {
        map_data(frames + i, REUSED_VA + i * 0x1000);
    }
    // SAFETY: the frames were just mapped read-write there, and nothing
    // else refers to them.
    unsafe { core::slice::from_raw_parts_mut(mapped(REUSED_VA), count * 0x1000 / 8) }
}

/// Memory reused after a revoke reads as zero, though what was made from
/// it before wrote all over it: the kernel zeroes a region when it resets,
/// as the first retype after a revoke does. The first round uses half the
/// region, so the half never used must still be zero after the reset.
pub fn reuse(info: &BootInfo) {
    let base = info.empty.start + 32;
    let parent = untyped_at_least(info, 18);
    let region = base;
    let table = base + 1;
    let frames = base + 2;

    let carve = try_retype(parent, object::UNTYPED, 16, region, 1);
    ok("carve the region", carve);
    make(parent, object::PAGE_TABLE, table);
    map_table(table, REUSED_VA);

    let words = mapped_frames(region, frames, REUSED_FRAMES / 2);
    words.fill(VALUE);
    ok("revoke the frames", slot(region).revoke());

    let words = mapped_frames(region, frames, REUSED_FRAMES);
    let dirty = words.iter().position(|&word| word != 0);
    assert!(
        dirty.is_none(),
        "reused memory isn't zero at word {dirty:?}"
    );

    ok("revoke", slot(parent).revoke());
    println!("memory reused after a revoke starts out zero");
}

/// Memory that is mapped past the caches has what was written through them before, and what
/// is written then. On a machine whose caches are real, the first fails if the kernel doesn't
/// empty them: the page was written a moment ago.
pub fn uncached(info: &BootInfo) {
    let base = info.empty.start + 32;
    let parent = untyped_at_least(info, 22);
    let (big, table, frame) = (base, base + 1, base + 2);
    make(parent, object::FRAME_2M, big);
    make(parent, object::PAGE_TABLE, table);
    make(parent, object::FRAME_4K, frame);

    let va = addresses(0);
    let uncached = attr::EXECUTE_NEVER | attr::UNCACHED;
    let too_big = vspace::map_frame(big, VSPACE, addresses(1), RW, uncached);
    fails("2 MiB uncached", too_big, error::INVALID_ARGUMENT);
    ok("map the table", vspace::map_page_table(table, VSPACE, va));

    let words = PAGE / size_of::<u64>();
    let value = |round: u64, index: usize| VALUE << 32 | round << 16 | index as u64;
    for round in 0..16 {
        let cached = vspace::map_frame(frame, VSPACE, va, RW, attr::EXECUTE_NEVER);
        ok("map cached", cached);
        for index in 0..words {
            // SAFETY: the page was just mapped read-write, and is this function's.
            let word = unsafe { mapped::<u64>(va).add(index) };
            // SAFETY: as above.
            unsafe { word.write_volatile(value(round, index)) };
        }
        ok("unmap", vspace::unmap_frame(frame));

        let mapping = vspace::map_frame(frame, VSPACE, va, RW, uncached);
        ok("map uncached", mapping);
        for index in 0..words {
            // SAFETY: as above.
            let word = unsafe { mapped::<u64>(va).add(index) };
            // SAFETY: as above.
            let found = unsafe { word.read_volatile() };
            assert_eq!(found, value(round, index), "word {index} of those cached");
            // SAFETY: as above.
            unsafe { word.write_volatile(!found) };
            // SAFETY: as above.
            let changed = unsafe { word.read_volatile() };
            assert_eq!(changed, !found, "word {index}, written past the caches");
        }
        sap_rt::sys::drain_writes();
        ok("unmap", vspace::unmap_frame(frame));
    }

    ok("revoke", slot(parent).revoke());
    println!("memory mapped past the caches has what was written through them");
}
