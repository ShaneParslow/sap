//! Generates Rust from this program's component schema (`resolver.capnp`).

fn main() {
    sap_bindings::components(&["resolver"]);
}
