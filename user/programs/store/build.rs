//! Generates Rust from this program's component schema (`store.capnp`).

fn main() {
    sap_bindings::components(&["store"]);
}
