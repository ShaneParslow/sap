//! What `CNODE_IDENTIFY` reports about a capability: its object type
//! (`crate::object`), flags, and for untyped memory its size and place.

/// No other capability names the same object. For a frame this means
/// that, once its holder maps it, nobody else can map it: page transfer
/// relies on it. Never set for untyped memory, whose region other untyped
/// capabilities can cover.
pub const EXCLUSIVE: usize = 1 << 0;
/// A frame or page-table capability that is mapped somewhere.
pub const MAPPED: usize = 1 << 1;
/// Untyped memory or a frame that is a device's, not RAM.
pub const DEVICE: usize = 1 << 2;
/// Capabilities derived from this one are still there: what `CNODE_REVOKE` would
/// delete. Whoever gives out copies of a capability that it badged learns this way that
/// nobody has one any more.
pub const HAS_CHILDREN: usize = 1 << 3;

/// Result word indices. For untyped memory, `SIZE_BITS` and `PADDR` say how
/// large it is and where; for anything else they are 0.
pub const OBJECT_TYPE: usize = 0;
pub const FLAGS: usize = 1;
pub const SIZE_BITS: usize = 2;
pub const PADDR: usize = 3;
pub const LENGTH: usize = 4;
