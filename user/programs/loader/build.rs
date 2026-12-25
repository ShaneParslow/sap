//! Generates Rust from this program's component schema (`loader.capnp`).

fn main() {
    sap_bindings::components(&["loader"]);
}
