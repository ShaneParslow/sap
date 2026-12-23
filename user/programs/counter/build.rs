//! Generates Rust from this program's component schema (`counter.capnp`).

fn main() {
    sap_bindings::components(&["counter"]);
}
