//! Generates Rust from this program's component schema (`peer.capnp`).

fn main() {
    sap_bindings::components(&["peer"]);
}
