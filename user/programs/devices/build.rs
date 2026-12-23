//! Generates Rust from the component schemas of this program (`devices.capnp`)
//! and of the driver it starts (`virtio-block.capnp`).

fn main() {
    sap_bindings::components(&["devices", "virtio-block"]);
}
