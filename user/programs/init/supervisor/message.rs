//! Reading the Cap'n Proto descriptions of components the supervisor is
//! given (`Component` in `interfaces/system/supervisor.capnp`), and keeping
//! copies of them. One that can't be read is a `StartError::BadComponent`,
//! so `?` works on every read.

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::{account, limits, untyped};
use sap_interfaces::supervisor_capnp::component;
use sap_interfaces::words;

use super::StartError;

impl From<capnp::Error> for StartError {
    fn from(_: capnp::Error) -> Self {
        StartError::BadComponent
    }
}

impl From<capnp::NotInSchema> for StartError {
    fn from(_: capnp::NotInSchema) -> Self {
        StartError::BadComponent
    }
}

/// The text of a message's field.
pub(super) fn text(field: capnp::Result<capnp::text::Reader<'_>>) -> Result<&str, StartError> {
    field?.to_str().map_err(|_| StartError::BadComponent)
}

/// A component's description, copied out of the message it came in: to
/// start it later, or again.
pub(super) struct Kept(Vec<usize>);

impl Kept {
    pub fn new(component: component::Reader) -> Result<Kept, StartError> {
        // Its content, and a word for the root pointer.
        let size = component.total_size()?.word_count as usize + 1;
        let mut space = vec![0u64; size];
        let mut allocator = SingleSegmentAllocator::new(sap_ring::as_bytes_mut(&mut space));
        let mut message = Builder::new(&mut allocator);
        message.set_root(component)?;

        let mut kept = vec![0usize; size];
        let length = words::pack(&message, &mut kept).ok_or(StartError::BadComponent)?;
        kept.truncate(length);
        Ok(Kept(kept))
    }

    /// Call `f` with the component.
    pub fn read<T>(
        &self,
        f: impl FnOnce(component::Reader) -> Result<T, StartError>,
    ) -> Result<T, StartError> {
        let segment = [words::bytes(&self.0)];
        let reader = words::reader(&segment);
        f(reader.get_root::<component::Reader>()?)
    }
}

/// The terms of `limits`, which must ask for untyped memory.
pub(super) fn untyped_terms(limits: limits::Reader) -> Result<untyped::Reader, StartError> {
    match limits.get_memory().which()? {
        limits::memory::Untyped(terms) => Ok(terms?),
        limits::memory::Account(_) => Err(StartError::BadComponent),
    }
}

/// The terms of `limits`, which must ask for a memory account.
pub(super) fn account_terms(limits: limits::Reader) -> Result<account::Reader, StartError> {
    match limits.get_memory().which()? {
        limits::memory::Account(terms) => Ok(terms?),
        limits::memory::Untyped(_) => Err(StartError::BadComponent),
    }
}
