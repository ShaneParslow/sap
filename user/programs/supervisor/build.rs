//! Generates Rust from this program's component schema (`supervisor.capnp`).

fn main() {
    sap_bindings::components(&["supervisor"]);
}
