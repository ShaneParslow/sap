//! Builds `user/programs/peer`, the program the checks start in processes of their
//! own, and points `PEER_ELF` at it for `include_bytes!`; generates the
//! component schemas of `check`, and of the programs whose bootstrap messages the
//! checks write.

use std::path::PathBuf;

include!("../../build_program.rs");

fn main() {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let peer = build_user_programs(&dir.join("../.."), &["peer"]).remove(0);
    println!("cargo:rustc-env=PEER_ELF={}", peer.display());
    sap_bindings::components(&[
        "check", "counter", "devices", "launcher", "network", "peer", "random", "store", "tally",
    ]);
}
