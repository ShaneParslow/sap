//! Building a component's bootstrap message: the Cap'n Proto struct a
//! program starts from, with the settings the request gives it, the index of
//! each of its imports, the hashes of the images of the programs it names, and the
//! manifests of those that drive devices, if it wants them. `sap_bootstrap` writes it.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use capnp::traits::HasStructSize;
use capnp::{any_pointer, struct_list};
use sap_bootstrap::{Error, Message, to_words};
use sap_interfaces::component_capnp::{NO_IMPORT, manifest};
use sap_rt::channels::MAX_CALL;

use crate::catalog::Programs;
use crate::plan::{Planned, Route};
use crate::{Refused, refused, text};

/// The bootstrap message of `planned`: its settings, with every import field
/// set to the import's index, every image-hash field to the hash of that
/// program's image, and every field for drivers to their manifests. Its
/// imports are the routes the resolver gives it, in the manifest's order,
/// without those that are none.
pub fn build(planned: &Planned, programs: &Programs) -> Result<Vec<u8>, Refused> {
    let manifest = planned.program.manifest;
    let bad = |why: Error| {
        let why = format!("{}: settings {why}", planned.name);
        refused(why)
    };
    let malformed = |_| bad("with a malformed manifest");

    // Before there is memory for it: a manifest can say anything. Its description wouldn't
    // fit a call on the composition.
    let data = manifest.get_data_words() as usize;
    let pointers = manifest.get_pointers() as usize;
    if data + pointers > MAX_CALL {
        return Err(refused(format!(
            "{}: too large a bootstrap struct",
            planned.name
        )));
    }

    let mut message = Message::new(data, pointers, planned.settings).map_err(bad)?;
    set_imports(&mut message, manifest, &planned.routes).map_err(bad)?;

    for field in manifest.get_image_hashes().map_err(malformed)? {
        let name = text(field.get_program()).ok_or_else(|| bad("with a malformed manifest"))?;
        let program = programs.find(name)?.manifest;
        let hash = program.get_image_hash().map_err(malformed)?;
        let set = message.set_data(field.get_pointer().into(), hash);
        set.map_err(bad)?;
    }

    for pointer in manifest.get_driver_lists().map_err(malformed)? {
        let drivers = drivers(programs).map_err(malformed)?;
        let set = message.set_message(pointer.into(), &drivers);
        set.map_err(bad)?;
    }
    Ok(message.into_bytes())
}

/// Set each import field `manifest` declares to the import's index among those of
/// `routes` that aren't none, in `message`. Or why it can't be.
fn set_imports(
    message: &mut Message,
    manifest: manifest::Reader,
    routes: &[Route],
) -> Result<(), Error> {
    let imports = manifest
        .get_imports()
        .map_err(|_| "with a malformed manifest")?;
    let mut next = 0..;
    for (import, route) in imports.iter().zip(routes) {
        let index = match route {
            Route::None => NO_IMPORT,
            _ => next.next().expect("a number for each"),
        };
        message.set_number(import.get_offset() as usize, index)?;
    }
    Ok(())
}

/// The manifests of those of `programs` that drive devices, as a message of its own whose
/// root is the list.
fn drivers(programs: &Programs) -> capnp::Result<Vec<u64>> {
    let drivers: Vec<manifest::Reader> = programs.drivers().collect();
    // The root pointer and the list's tag; and each manifest, which the list may have a
    // larger struct for.
    let mut length = 2;
    for driver in &drivers {
        let struct_size = manifest::Builder::STRUCT_SIZE.total();
        length += driver.total_size()?.word_count as usize + struct_size as usize;
    }

    let mut scratch = vec![0; length];
    let mut allocator = SingleSegmentAllocator::new(sap_ring::as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let root = message.init_root::<any_pointer::Builder>();
    let mut list: struct_list::Builder<manifest::Owned> = root.initn_as(drivers.len() as u32);
    for (index, driver) in drivers.into_iter().enumerate() {
        list.set_with_caveats(index as u32, driver)?;
    }

    // Copied, as the allocator clears its memory in the end.
    Ok(to_words(message.get_segments_for_output()[0]))
}
