//! Generate Rust from the schemas of Cap'n Proto's RPC messages and of what a
//! connection answers itself. Needs the `capnp` schema compiler on the PATH.

use std::path::Path;

fn main() {
    let schemas = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../interfaces/system");
    let mut compiler = capnpc::CompilerCommand::new();
    compiler.src_prefix(&schemas).no_rpc();
    for name in ["rpc.capnp", "connection.capnp"] {
        let schema = schemas.join(name);
        println!("cargo:rerun-if-changed={}", schema.display());
        compiler.file(schema);
    }
    compiler
        .run()
        .expect("compiling the schemas (is the capnp tool installed?)");
}
