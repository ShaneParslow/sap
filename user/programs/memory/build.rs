//! Generates Rust from this program's component schema (`memory.capnp`).

fn main() {
    sap_bindings::components(&["memory"]);
}
