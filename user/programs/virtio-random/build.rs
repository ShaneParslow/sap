//! Generates Rust from this program's component schema (`virtio-random.capnp`).

fn main() {
    sap_bindings::components(&["virtio-random"]);
}
