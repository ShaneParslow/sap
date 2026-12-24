//! Generate Rust from the schema of what a connection answers itself. Needs the
//! `capnp` schema compiler on the PATH.

use std::path::Path;

fn main() {
    let schemas = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../interfaces/system");
    let mut compiler = capnpc::CompilerCommand::new();
    compiler.src_prefix(&schemas).no_rpc();
    let schema = schemas.join("connection.capnp");
    println!("cargo:rerun-if-changed={}", schema.display());
    compiler.file(schema);
    compiler
        .run()
        .expect("compiling the schema (is the capnp tool installed?)");
}
