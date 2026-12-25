//! Generate host bindings for the schemas this crate reads and writes: the
//! system's (at the crate root) and the bootstrap messages of the programs
//! that start before the store and the log (`components`). Those refer to
//! the system's as `sap_interfaces`, as programs' generated code does
//! (`tools/bindings`); `lib.rs` names this crate so.

use std::path::Path;

/// The system's schemas, under `interfaces/`.
const SYSTEM: [&str; 6] = [
    "system/component.capnp",
    "system/loader.capnp",
    "system/memory.capnp",
    "system/native.capnp",
    "system/resolver.capnp",
    "system/supervisor.capnp",
];

/// The programs whose bootstrap messages this crate writes.
const PROGRAMS: [&str; 4] = ["loader", "memory", "resolver", "supervisor"];

/// A schema file's id, which is its first line.
fn file_id(path: &Path) -> u64 {
    let text = std::fs::read_to_string(path).unwrap();
    let line = text.lines().next().unwrap_or_default();
    let id = line
        .strip_prefix("@0x")
        .and_then(|line| line.strip_suffix(';'))
        .expect("a schema's first line is its id");
    u64::from_str_radix(id, 16).unwrap()
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let interfaces = root.join("interfaces");

    let mut system = capnpc::CompilerCommand::new();
    system.src_prefix(&interfaces);
    let mut ids = Vec::new();
    for schema in SYSTEM {
        let path = interfaces.join(schema);
        println!("cargo:rerun-if-changed={}", path.display());
        ids.push(file_id(&path));
        system.file(path);
    }
    system
        .run()
        .expect("compiling the schemas (is the capnp tool installed?)");

    let programs = root.join("user/programs");
    let mut components = capnpc::CompilerCommand::new();
    components
        .src_prefix(&programs)
        .import_path(&interfaces)
        .default_parent_module(vec!["components".into()])
        .crate_provides("sap_interfaces", ids);
    for name in PROGRAMS {
        let path = programs.join(name).join(format!("{name}.capnp"));
        println!("cargo:rerun-if-changed={}", path.display());
        components.file(path);
    }
    components
        .run()
        .expect("compiling the bootstrap messages' schemas");
}
