//! The programs the resolver may run: each a hash and a manifest, what the
//! program declares about itself (`interfaces/system/component.capnp`). The
//! list came with the resolver's bootstrap, from its supervisor, so an entry
//! that can't be read is a mistake in the build, and panics.

use sap_interfaces::component_capnp::manifest;
use sap_interfaces::resolver_capnp::catalog_entry;

use crate::{Refused, Status, refused, text};

/// What `program` declares: its imports, exports, limits and bootstrap
/// struct.
pub fn manifest_of<'a>(program: catalog_entry::Reader<'a>) -> manifest::Reader<'a> {
    program
        .get_manifest()
        .expect("resolver: a program without a manifest")
}

/// The name of `program`, its crate's.
pub fn name_of<'a>(program: catalog_entry::Reader<'a>) -> &'a str {
    text(manifest_of(program).get_name()).expect("resolver: a program without a name")
}

/// The program of `programs` named `name`.
pub fn find<'a>(
    programs: &[catalog_entry::Reader<'a>],
    name: &str,
) -> Result<catalog_entry::Reader<'a>, Refused> {
    programs
        .iter()
        .copied()
        .find(|&program| name_of(program) == name)
        .ok_or_else(|| refused(Status::NoSuchProgram, alloc::format!("no program {name}")))
}

/// The name of the export of `program` that serves `interface`, if one does.
pub fn export_serving(program: catalog_entry::Reader<'_>, interface: u64) -> Option<&str> {
    let exports = manifest_of(program).get_exports().ok()?;
    let export = exports.iter().find(|e| e.get_interface() == interface)?;
    text(export.get_name())
}
