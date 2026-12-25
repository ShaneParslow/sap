//! Generates Rust from this program's component schema (`virtio-ethernet.capnp`).

fn main() {
    sap_bindings::components(&["virtio-ethernet"]);
}
