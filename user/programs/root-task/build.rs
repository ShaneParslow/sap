//! Builds every program the system boots with and writes the bootstrap
//! messages of the three the root task starts, for `main.rs` to include: the memory
//! manager's; the supervisor's, which holds, through the resolver's, the manifests of the
//! programs that can be started and the boot request; and the loader's, which holds those
//! programs, each named by the BLAKE3 hash of its image (`tools/manifests`).

use std::path::{Path, PathBuf};

use sap_manifests::{Program, Request};

include!("../../build_program.rs");

/// The programs that can be started, by crate name under
/// user/programs/.
const PROGRAMS: &[&str] = &[
    "bridge",
    "check",
    "composer",
    "counter",
    "devices",
    "launcher",
    "log",
    "peer",
    "probe",
    "network",
    "random",
    "resolver",
    "session",
    "sigmastar-ethernet",
    "sigmastar-random",
    "store",
    "tally",
    "virtio-block",
    "virtio-ethernet",
    "virtio-random",
    "virtio-serial",
    "watchdog",
];

/// Those that the root task starts itself, and the variables that tell it where their
/// images are.
const FIRST: &[(&str, &str)] = &[
    ("memory", "MEMORY_ELF"),
    ("supervisor", "SUPERVISOR_ELF"),
    ("loader", "LOADER_ELF"),
];

/// What to run: `SAP_BOOT`, the name of a request in `requests` or of a
/// program.
fn boot_request(requests: &Path, interfaces: &Path, user: &Path) -> Request {
    let boot = std::env::var("SAP_BOOT").unwrap_or_else(|_| "check".into());
    println!("cargo:rerun-if-changed={}", requests.display());
    let file = requests.join(format!("{boot}.capnp"));
    if file.exists() {
        return Request::read(&file, interfaces, user);
    }
    assert!(
        PROGRAMS.contains(&boot.as_str()),
        "SAP_BOOT={boot}: no request {} and no such program",
        file.display()
    );
    Request::one(&boot)
}

fn main() {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let user = dir.join("../..");
    let interfaces = user.join("../interfaces");

    let mut declared = sap_manifests::declared(&user.join(".."), PROGRAMS, |file| {
        println!("cargo:rerun-if-changed={}", file.display());
    });

    let first = FIRST.iter().map(|&(name, _)| name);
    let names: Vec<&str> = PROGRAMS.iter().copied().chain(first).collect();
    let images = build_user_programs(&user, &names);
    let (images, first_images) = images.split_at(PROGRAMS.len());

    let programs = PROGRAMS.iter().zip(images).map(|(&name, elf)| {
        let image = std::fs::read(elf).unwrap();
        let declared = declared.remove(name);
        let declared = declared.unwrap_or_else(|| panic!("{name} declares no bootstrap struct"));
        Program::new(name, image, &declared)
    });
    let programs: Vec<Program> = programs.collect();
    let request = boot_request(&user.join("../boot"), &interfaces, &user);

    let supervisor = sap_manifests::supervisor_bootstrap(&programs, &request);
    std::fs::write(out.join("supervisor-bootstrap.bin"), supervisor).unwrap();
    let loader = sap_manifests::loader_bootstrap(&programs);
    std::fs::write(out.join("loader-bootstrap.bin"), loader).unwrap();
    let memory = sap_manifests::memory_bootstrap();
    std::fs::write(out.join("memory-bootstrap.bin"), memory).unwrap();

    for ((_, variable), elf) in FIRST.iter().zip(first_images) {
        println!("cargo:rustc-env={variable}={}", elf.display());
    }
}
