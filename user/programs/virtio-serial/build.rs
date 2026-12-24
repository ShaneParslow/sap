//! Generates Rust from this program's component schema (`virtio-serial.capnp`).

fn main() {
    sap_bindings::components(&["virtio-serial"]);
}
