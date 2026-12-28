//! Generates Rust from this program's component schema (`devices.capnp`).

fn main() {
    sap_bindings::components(&["devices"]);
}
