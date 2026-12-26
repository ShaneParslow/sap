//! Mapping frames that a program was given, or made, into its address space.

use sap_process::process_slot;
use sap_sys::abi::attr;
use sap_sys::{sys, vspace};

#[cfg(feature = "heap")]
use crate::addresses::Addresses;

/// Map the frame at `frame` at `address` with `rights` (`sap_abi::rights`), not for running
/// code from. The address is one that has its page tables (`crate::addresses`).
pub fn map(frame: usize, address: usize, rights: usize) -> Result<(), sys::Error> {
    map_as(frame, address, rights, 0)
}

/// `map` with `attributes` (`sap_abi::attr`) too.
fn map_as(
    frame: usize,
    address: usize,
    rights: usize,
    attributes: usize,
) -> Result<(), sys::Error> {
    let attributes = attr::EXECUTE_NEVER | attributes;
    vspace::map_frame(frame, process_slot::VSPACE, address, rights, attributes)
}

/// Map `frames` one after the other, for as long as the program runs, with `rights` as
/// `map` does; the address of the first.
#[cfg(feature = "heap")]
pub fn map_for_good(frames: &[usize], rights: usize) -> Result<usize, sys::Error> {
    map_all(frames, rights, 0)
}

/// `map_for_good` past the caches, for memory shared with a device that doesn't look into
/// them. The frames mustn't be mapped any other way.
#[cfg(feature = "heap")]
pub fn map_uncached_for_good(frames: &[usize], rights: usize) -> Result<usize, sys::Error> {
    map_all(frames, rights, attr::UNCACHED)
}

/// `map_for_good` with `attributes` (`sap_abi::attr`) too.
#[cfg(feature = "heap")]
fn map_all(frames: &[usize], rights: usize, attributes: usize) -> Result<usize, sys::Error> {
    let addresses = Addresses::new(frames.len())?;
    for (index, &frame) in frames.iter().enumerate() {
        if let Err(error) = map_as(frame, addresses.page(index), rights, attributes) {
            for &frame in &frames[..index] {
                let _ = vspace::unmap_frame(frame);
            }
            return Err(error);
        }
    }

    let start = addresses.start();
    core::mem::forget(addresses);
    Ok(start)
}
