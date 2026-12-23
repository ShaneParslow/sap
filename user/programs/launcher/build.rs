//! Generates Rust from this program's component schema (`launcher.capnp`).

fn main() {
    sap_bindings::components(&["launcher"]);
}
