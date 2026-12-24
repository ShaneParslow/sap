//! Generates Rust from this program's component schema (`bridge.capnp`).

fn main() {
    sap_bindings::components(&["bridge"]);
}
