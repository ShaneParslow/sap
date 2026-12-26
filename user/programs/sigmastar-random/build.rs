//! Generates Rust from this program's component schema (`sigmastar-random.capnp`).

fn main() {
    sap_bindings::components(&["sigmastar-random"]);
}
