//! Generates Rust from this program's component schema (`probe.capnp`).

fn main() {
    sap_bindings::components(&["probe"]);
}
