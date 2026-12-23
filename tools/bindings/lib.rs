//! Generates Rust from sap's Cap'n Proto schemas, for build scripts:
//! `interfaces` for the system's, which `sap-interfaces` holds, and
//! `components` for programs' own. Needs the `capnp` schema compiler on the
//! PATH.
//!
//! capnpc writes the structs, without capnp-rust's RPC code (`no_rpc`, from a
//! fork the root `Cargo.toml` patches in until upstream has it), which needs
//! capnp's `alloc` feature, under which building any message allocates. The
//! rest is written here, from the same request of the schema compiler
//! (`schema.rs`): clients, servers and the accessors of capability fields,
//! over `sap-rpc` (`rpc.rs`); and labels for the calls that are plain kernel
//! messages (`methods.rs`; `interfaces/README.md` describes them).

mod methods;
mod rpc;
mod schema;

use std::path::{Path, PathBuf};

use capnp::message::ReaderOptions;
use capnp::schema_capnp::code_generator_request;
use capnpc::CompilerCommand;

use schema::Schemas;

/// Generate the schemas `names`, by path under interfaces/, for the crate root
/// of `sap-interfaces`: `$OUT_DIR/<path>/<name>_capnp.rs` for each, and
/// `methods.rs` and `rpc.rs` for all of them.
pub fn interfaces(names: &[&str]) {
    let interfaces = root().join("interfaces");
    let mut command = CompilerCommand::new();
    command.src_prefix(&interfaces);
    for name in names {
        add(&mut command, interfaces.join(name));
    }

    let schemas = generate(command, "crate");
    write("methods.rs", &methods::generate(&schemas));
    write("rpc.rs", &rpc::generate(&schemas));
}

/// Generate the schemas of the programs `names` (`user/programs/<name>/
/// <name>.capnp`), for the crate to include in its module `components`: each
/// one's `$OUT_DIR/<name>/<name>_capnp.rs` as `components::<name>_capnp`, and
/// if they have interfaces or structs with capability fields,
/// `$OUT_DIR/rpc.rs` for those. What they use from interfaces/ comes from
/// `sap-interfaces`.
pub fn components(names: &[&str]) {
    let interfaces = root().join("interfaces");
    let programs = root().join("user/programs");
    println!("cargo:rerun-if-changed={}", interfaces.display());

    let mut command = CompilerCommand::new();
    command
        .src_prefix(&programs)
        .import_path(&interfaces)
        .default_parent_module(vec!["components".into()])
        .crate_provides("sap_interfaces", file_ids(&interfaces));
    for name in names {
        add(
            &mut command,
            programs.join(name).join(format!("{name}.capnp")),
        );
    }

    let schemas = generate(command, "crate::components");
    write("rpc.rs", &rpc::generate(&schemas));
}

/// The top of the repository.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Have `command` compile the schema at `path`.
fn add(command: &mut CompilerCommand, path: PathBuf) {
    println!("cargo:rerun-if-changed={}", path.display());
    command.file(path);
}

/// Run `command`, whose files' modules are in `module`: what they define.
fn generate(mut command: CompilerCommand, module: &str) -> Schemas {
    let path = out().join("request.bin");
    command
        .no_rpc()
        .raw_code_generator_request_path(&path)
        .run()
        .expect("compiling schemas (is the capnp tool installed?)");

    // What the schema compiler told capnpc, for the code capnpc doesn't write.
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
    let message = capnp::serialize::read_message(file, ReaderOptions::new()).unwrap();
    let request = message
        .get_root::<code_generator_request::Reader>()
        .unwrap();
    Schemas::read(request, module)
}

fn out() -> PathBuf {
    PathBuf::from(std::env::var("OUT_DIR").unwrap())
}

fn write(name: &str, code: &str) {
    std::fs::write(out().join(name), code).unwrap();
}

/// The file ids of the schemas under `dir`: in each, the first line that
/// starts with `@0x`.
fn file_ids(dir: &Path) -> Vec<u64> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            ids.extend(file_ids(&path));
        } else if path.extension().is_some_and(|e| e == "capnp") {
            let text = std::fs::read_to_string(&path).unwrap();
            let id = text
                .lines()
                .find_map(|line| line.strip_prefix("@0x"))
                .and_then(|line| line.strip_suffix(';'))
                .unwrap_or_else(|| panic!("{}: no file id", path.display()));
            ids.push(u64::from_str_radix(id, 16).unwrap());
        }
    }
    ids
}
