//! Write a program that was built, and isn't to be part of the boot image, to files for
//! whoever installs it (`Launcher.install` in `interfaces/system/launcher.capnp`):
//! `<name>.manifest`, whose hash is the program's, and `<name>.image`.
//! `tools/package.sh` builds the program and runs this.
//!
//!     package <name> <ELF file> <directory>

use std::path::Path;

use sap_manifests::Program;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [name, elf, to] = &arguments[..] else {
        eprintln!("usage: package <name> <ELF file> <directory>");
        std::process::exit(2);
    };

    let sap = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut declared = sap_manifests::declared(&sap, &[name], |_| ());
    let declared = declared.remove(name);
    let declared = declared.unwrap_or_else(|| panic!("{name} declares no bootstrap struct"));

    let image = std::fs::read(elf).expect("reading the program");
    let program = Program::new(name, image, &declared);
    let to = Path::new(to);
    let written = std::fs::write(to.join(format!("{name}.manifest")), &program.manifest);
    written.expect("writing the manifest");
    let written = std::fs::write(to.join(format!("{name}.image")), &program.image);
    written.expect("writing the image");

    let hash = blake3::hash(&program.manifest).to_hex();
    println!("{name} {hash}");
}
