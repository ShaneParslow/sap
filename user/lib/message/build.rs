//! Generate Rust from the schema of Cap'n Proto's RPC messages. Needs the `capnp`
//! schema compiler on the PATH.

use std::path::Path;

fn main() {
    let schemas = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../interfaces/system");
    let schema = schemas.join("rpc.capnp");
    println!("cargo:rerun-if-changed={}", schema.display());

    let mut compiler = capnpc::CompilerCommand::new();
    compiler.src_prefix(&schemas).no_rpc().file(schema);
    compiler
        .run()
        .expect("compiling the schema (is the capnp tool installed?)");
}
