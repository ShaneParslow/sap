//! Generates Rust from this program's component schema (`virtio-block.capnp`).

fn main() {
    sap_bindings::components(&["virtio-block"]);
}
