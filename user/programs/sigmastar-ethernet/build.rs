//! Generates Rust from this program's component schema (`sigmastar-ethernet.capnp`).

fn main() {
    sap_bindings::components(&["sigmastar-ethernet"]);
}
