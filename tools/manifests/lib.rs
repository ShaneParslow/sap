//! What the root task's build works out from the schemas, so that nothing
//! has to at boot, and `tools/package.sh` for a program that isn't in the boot image:
//!
//! - `declarations`: each program's manifest, what it declares about itself
//!   with the annotations of `interfaces/system/component.capnp` on its
//!   bootstrap struct;
//! - `boot`: the bootstrap messages of the programs that start first (the
//!   memory manager, the supervisor, the loader and the resolver), with the programs
//!   that can be started and the boot request.
//!
//! Which component serves which import isn't decided here: that is the
//! resolver's, at runtime.

mod boot;
mod declarations;

pub use boot::{Program, Request, loader_bootstrap, memory_bootstrap, supervisor_bootstrap};
pub use declarations::declared;

// The generated code of programs' schemas names the system's schemas as the
// crate `sap_interfaces`, where programs find them; here they are this
// crate's.
extern crate self as sap_interfaces;

// The system's schemas (`build.rs`).
#[allow(dead_code, clippy::all)]
pub mod component_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/component_capnp.rs"));
}
#[allow(dead_code, clippy::all)]
pub mod loader_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/loader_capnp.rs"));
}
#[allow(dead_code, clippy::all)]
pub mod memory_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/memory_capnp.rs"));
}
#[allow(dead_code, clippy::all)]
pub mod native_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/native_capnp.rs"));
}
#[allow(dead_code, clippy::all)]
pub mod resolver_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/resolver_capnp.rs"));
}
#[allow(dead_code, clippy::all)]
pub mod supervisor_capnp {
    include!(concat!(env!("OUT_DIR"), "/system/supervisor_capnp.rs"));
}

/// The programs' bootstrap messages.
#[allow(dead_code, clippy::all)]
mod components {
    pub mod loader_capnp {
        include!(concat!(env!("OUT_DIR"), "/loader/loader_capnp.rs"));
    }
    pub mod memory_capnp {
        include!(concat!(env!("OUT_DIR"), "/memory/memory_capnp.rs"));
    }
    pub mod resolver_capnp {
        include!(concat!(env!("OUT_DIR"), "/resolver/resolver_capnp.rs"));
    }
    pub mod supervisor_capnp {
        include!(concat!(env!("OUT_DIR"), "/supervisor/supervisor_capnp.rs"));
    }
}

/// The bytes of the only segment of `message`: the flat encoding the
/// system's bootstrap messages and manifests are in. `what` names it, for
/// the error if it has more.
fn flat<A: capnp::message::Allocator>(message: &capnp::message::Builder<A>, what: &str) -> Vec<u8> {
    let segments = message.get_segments_for_output();
    assert_eq!(segments.len(), 1, "{what}: one segment");
    segments[0].to_vec()
}

/// Call `f` with a reader of the flat message `bytes`.
fn read_flat<T>(
    bytes: &[u8],
    f: impl FnOnce(&capnp::message::Reader<capnp::message::SegmentArray>) -> T,
) -> T {
    let segments = [bytes];
    f(&capnp::message::Reader::new(
        capnp::message::SegmentArray::new(&segments),
        capnp::message::ReaderOptions::new(),
    ))
}
