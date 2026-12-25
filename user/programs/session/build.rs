//! Generates Rust from this program's component schema (`session.capnp`).

fn main() {
    sap_bindings::components(&["session"]);
}
