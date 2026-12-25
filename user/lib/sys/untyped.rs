//! Untyped memory invocations.

use sap_abi::args::untyped_retype::{
    COUNT, DEST_DEPTH, DEST_INDEX, LENGTH, OBJECT_TYPE, SIZE_BITS,
};
use sap_abi::label;

use crate::cnode::SlotRef;
use crate::sys::{Error, invoke};

/// Create `count` objects of `object_type` (`sap_abi::object`) from the
/// untyped capability at `untyped`, with capabilities in the slot `first` and
/// those after it, in the same CNode. `size_bits` is the object size for
/// untyped memory and the slot count for CNodes, in bits.
pub fn retype(
    untyped: usize,
    object_type: usize,
    size_bits: usize,
    first: SlotRef,
    count: usize,
) -> Result<(), Error> {
    let mut words = [0; LENGTH];
    words[OBJECT_TYPE] = object_type as u64;
    words[SIZE_BITS] = size_bits as u64;
    words[DEST_INDEX] = first.index as u64;
    words[DEST_DEPTH] = first.depth as u64;
    words[COUNT] = count as u64;
    invoke(untyped, label::UNTYPED_RETYPE, &words, &[first.root]).map(drop)
}
