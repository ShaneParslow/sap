//! Generates Rust from this program's component schema (`log.capnp`).

fn main() {
    sap_bindings::components(&["log"]);
}
