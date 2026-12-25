//! Generates Rust from this program's component schema (`random.capnp`).

fn main() {
    sap_bindings::components(&["random"]);
}
