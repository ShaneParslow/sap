//! Generates Rust from the component schema of this program.

fn main() {
    sap_bindings::components(&["allwinner-watchdog"]);
}
