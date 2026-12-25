//! Generates Rust from this program's component schema (`network.capnp`).

fn main() {
    sap_bindings::components(&["network"]);
}
