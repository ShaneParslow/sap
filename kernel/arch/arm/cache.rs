//! Getting what was written out of the data cache, where it may still be, to those who don't
//! look into it: the CPUs' instruction caches (`sync_code`), and devices
//! (`empty_caches`).

use core::arch::asm;

use crate::cpu;

/// From this many bytes on, the whole data cache is cleaned instead of the lines of
/// what was written: as many as it has, or about.
const WHOLE_FROM: usize = 32 << 10;

/// Let all CPUs execute what was just written to the `size` bytes of RAM at physical
/// address `pa`: they may have fetched what was there before.
pub fn sync_code(pa: usize, size: usize) {
    // Cleaning by address reaches what other CPUs' caches have of it too, the other doesn't.
    if size < WHOLE_FROM || cpu::others().next().is_some() {
        clean_range(super::phys_to_virt(pa), size);
    } else {
        clean_all();
    }

    // SAFETY: only has all CPUs forget instructions that were fetched, all of them
    // (ICIALLUIS), and what was predicted about branches (BPIALLIS), after the writes are
    // where fetching sees them.
    unsafe {
        asm!("dsb ish", "mcr p15, 0, {zero}, c7, c1, 0", "mcr p15, 0, {zero}, c7, c1, 6",
             "dsb ish", "isb", zero = in(reg) 0, options(nostack));
    }
}

/// Have the `size` bytes of RAM at physical address `pa` in memory, and nothing of them in
/// a cache, of this CPU or another.
pub fn empty_caches(pa: usize, size: usize) {
    for address in lines(super::phys_to_virt(pa), size) {
        // SAFETY: only writes back what is cached of memory in the direct map, and forgets
        // it (DCCIMVAC).
        unsafe { asm!("mcr p15, 0, {}, c7, c14, 1", in(reg) address, options(nostack)) };
    }
    // SAFETY: only waits until that is done, for devices as well.
    unsafe { asm!("dsb sy", options(nostack)) };
}

/// The addresses of the lines of the data cache that the `size` bytes at `start` are in.
fn lines(start: usize, size: usize) -> impl Iterator<Item = usize> {
    let types: usize;
    // SAFETY: only reads CTR, which has the size of the smallest line, as the log2 of
    // its words.
    unsafe { asm!("mrc p15, 0, {}, c0, c0, 1", out(reg) types, options(nomem, nostack)) };
    let line = 4 << (types >> 16 & 0xf);
    (start & !(line - 1)..start + size).step_by(line)
}

/// Write the lines of the data cache with the `size` bytes at `start` to where
/// instructions are fetched from (DCCMVAU).
fn clean_range(start: usize, size: usize) {
    for address in lines(start, size) {
        // SAFETY: only writes back what is cached of memory in the direct map.
        unsafe { asm!("mcr p15, 0, {}, c7, c11, 1", in(reg) address, options(nostack)) };
    }
}

/// Write the whole first-level data cache back, line by line (DCCSW). The second level
/// is where instructions are fetched from too. This is for one CPU: another's cache isn't
/// touched.
fn clean_all() {
    let geometry: usize;
    // SAFETY: chooses the first-level data cache (CSSELR) and reads its geometry
    // (CCSIDR). Nothing else uses that choice.
    unsafe {
        asm!("mcr p15, 2, {zero}, c0, c0, 0", "isb", "mrc p15, 1, {geometry}, c0, c0, 0",
             zero = in(reg) 0, geometry = out(reg) geometry, options(nostack));
    }
    let line_bits = (geometry & 0b111) + 4;
    let last_way = geometry >> 3 & 0x3ff;
    let last_set = geometry >> 13 & 0x7fff;

    // The way is in the highest bits, as many as it needs.
    let way_shift = (last_way as u32).leading_zeros();
    for way in 0..=last_way {
        for set in 0..=last_set {
            let line = way.unbounded_shl(way_shift) | set << line_bits;
            // SAFETY: only writes one line back.
            unsafe { asm!("mcr p15, 0, {}, c7, c10, 2", in(reg) line, options(nostack)) };
        }
    }
}
