//! Generates Rust from this program's component schema (`composer.capnp`).

fn main() {
    sap_bindings::components(&["composer"]);
}
