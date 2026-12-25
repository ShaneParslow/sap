//! Mapping frames that a program was given, or made, into its address space.

use sap_process::process_slot;
use sap_sys::abi::attr;
use sap_sys::{sys, vspace};

#[cfg(feature = "heap")]
use crate::addresses::Addresses;

/// Map the frame at `frame` at `address` with `rights` (`sap_abi::rights`), not for running
/// code from. The address is one that has its page tables (`crate::addresses`).
pub fn map(frame: usize, address: usize, rights: usize) -> Result<(), sys::Error> {
    let execute_never = attr::EXECUTE_NEVER;
    vspace::map_frame(frame, process_slot::VSPACE, address, rights, execute_never)
}

/// Map `frames` one after the other, for as long as the program runs, with `rights` as
/// `map` does; the address of the first.
#[cfg(feature = "heap")]
pub fn map_for_good(frames: &[usize], rights: usize) -> Result<usize, sys::Error> {
    let addresses = Addresses::new(frames.len())?;
    for (index, &frame) in frames.iter().enumerate() {
        if let Err(error) = map(frame, addresses.page(index), rights) {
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
