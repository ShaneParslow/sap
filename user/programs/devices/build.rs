//! Generates Rust from the component schemas of this program (`devices.capnp`)
//! and of the drivers it starts.

fn main() {
    sap_bindings::components(&[
        "devices",
        "sigmastar-ethernet",
        "virtio-block",
        "virtio-ethernet",
        "virtio-random",
        "virtio-serial",
        "watchdog",
    ]);
}
