//! Generates Rust from this program's component schema (`tally.capnp`).

fn main() {
    sap_bindings::components(&["tally"]);
}
