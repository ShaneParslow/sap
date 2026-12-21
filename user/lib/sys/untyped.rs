//! Untyped memory invocations.

use sap_abi::args::untyped_retype::{
    COUNT, LENGTH, NODE_DEPTH, NODE_INDEX, NODE_OFFSET, OBJECT_TYPE, SIZE_BITS,
};
use sap_abi::label;

use crate::cnode::SlotRef;
use crate::sys::{Error, invoke};

/// Create `count` objects of `object_type` (`sap_abi::object`) from the
/// untyped capability at `untyped`, with capabilities in slots
/// `offset..offset + count` of the CNode at `node`. `size_bits` is the
/// object size for untyped memory and the slot count for CNodes, in bits.
pub fn retype(
    untyped: usize,
    object_type: usize,
    size_bits: usize,
    node: SlotRef,
    offset: usize,
    count: usize,
) -> Result<(), Error> {
    let mut words = [0; LENGTH];
    words[OBJECT_TYPE] = object_type;
    words[SIZE_BITS] = size_bits;
    words[NODE_INDEX] = node.index;
    words[NODE_DEPTH] = node.depth;
    words[NODE_OFFSET] = offset;
    words[COUNT] = count;
    invoke(untyped, label::UNTYPED_RETYPE, &words, &[node.root]).map(drop)
}
