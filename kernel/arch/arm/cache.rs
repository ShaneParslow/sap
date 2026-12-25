//! Making code that was just written what the CPU executes: its instruction cache doesn't
//! see writes, which may still be in the data cache.

use core::arch::asm;

/// From this many bytes on, the whole data cache is cleaned instead of the lines of
/// what was written: as many as it has, or about.
const WHOLE_FROM: usize = 32 << 10;

/// Let the CPU execute what was just written to the `size` bytes of RAM at physical
/// address `pa`: it may have fetched what was there before.
pub fn sync_code(pa: usize, size: usize) {
    if size < WHOLE_FROM {
        clean_range(super::phys_to_virt(pa), size);
    } else {
        clean_all();
    }

    // SAFETY: only forgets instructions that were fetched, all of them (ICIALLU), and
    // what was predicted about branches (BPIALL), after the writes are where fetching
    // sees them.
    unsafe {
        asm!("dsb ish", "mcr p15, 0, {zero}, c7, c5, 0", "mcr p15, 0, {zero}, c7, c5, 6",
             "dsb ish", "isb", zero = in(reg) 0, options(nostack));
    }
}

/// Write the lines of the data cache with the `size` bytes at `start` to where
/// instructions are fetched from (DCCMVAU).
fn clean_range(start: usize, size: usize) {
    let types: usize;
    // SAFETY: only reads CTR, which has the size of the smallest line, as the log2 of
    // its words.
    unsafe { asm!("mrc p15, 0, {}, c0, c0, 1", out(reg) types, options(nomem, nostack)) };
    let line = 4 << (types >> 16 & 0xf);

    for address in (start & !(line - 1)..start + size).step_by(line) {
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
