//! The programs a request can be met with, each a manifest: what the program declares about
//! itself (`interfaces/system/component.capnp`). Those that a call brings
//! (`CatalogEntry` in `interfaces/system/resolver.capnp`) go before those that came with
//! the boot image, which are in the resolver's bootstrap message.
//!
//! A call's are whatever the caller says, so nothing in them is relied on: what can't be
//! read makes the request fail.

use alloc::vec::Vec;

use sap_interfaces::component_capnp::{import, manifest};
use sap_interfaces::resolver_capnp::catalog_entry;
use sap_process::parent;
use sap_rt::channels::MAX_CALL;

use crate::{Refused, refused, text};

/// A program that can be planned.
#[derive(Clone, Copy)]
pub struct Program<'a> {
    pub name: &'a str,
    /// What it declares: its imports, exports, limits and bootstrap struct.
    pub manifest: manifest::Reader<'a>,
    /// Its image, by index among the capabilities passed for the composition; none if it
    /// came with the boot image.
    pub image: Option<u32>,
}

impl<'a> Program<'a> {
    /// None if `manifest` can't be read, or not be described to the supervisor: with names
    /// longer than a request's, or more than fits a call.
    fn new(manifest: capnp::Result<manifest::Reader<'a>>, image: Option<u32>) -> Option<Self> {
        let manifest = manifest.ok()?;
        let words = manifest.total_size().ok()?.word_count;
        let is_name = |name: &str| name.len() <= parent::MAX_NAME;

        let mut exports = manifest.get_exports().ok()?.iter();
        let mut imports = manifest.get_imports().ok()?.iter();
        let is_described = words <= MAX_CALL as u64
            && exports.all(|export| text(export.get_name()).is_some_and(is_name))
            && imports.all(|import| match import.which() {
                Ok(import::Held(name)) => text(name).is_some_and(is_name),
                import => import.is_ok(),
            });

        let name = text(manifest.get_name()).filter(|name| is_name(name))?;
        is_described.then_some(Program {
            name,
            manifest,
            image,
        })
    }

    /// The names of its exports that serve `interface`.
    pub fn exports_serving(self, interface: u64) -> impl Iterator<Item = &'a str> {
        let exports = self.manifest.get_exports().ok().into_iter().flatten();
        exports
            .filter(move |export| export.get_interface() == interface)
            .filter_map(|export| text(export.get_name()))
    }

    /// Whether a request has to name it: it has an argument that only the request can give.
    /// A driver, whose device is one, isn't what a program that imports the driver's
    /// interface finds.
    fn needs_arguments(self) -> bool {
        let mut imports = self.manifest.get_imports().ok().into_iter().flatten();
        imports.any(|import| {
            matches!(import.which(), Ok(import::Argument(_))) && !import.get_is_optional()
        })
    }
}

/// All the programs there are for one request.
pub struct Programs<'a> {
    /// The call's.
    given: Vec<Program<'a>>,
    /// Those that came with the boot image.
    boot: Vec<Program<'a>>,
}

impl<'a> Programs<'a> {
    /// Those with `manifests`, which came with the boot image. They are from the build, so
    /// one that can't be read is a mistake there, and panics.
    pub fn boot(manifests: capnp::struct_list::Reader<'a, manifest::Owned>) -> Self {
        let programs = manifests
            .iter()
            .map(|manifest| Program::new(Ok(manifest), None).expect("resolver: a manifest"));
        Programs {
            given: Vec::new(),
            boot: programs.collect(),
        }
    }

    /// With those of `entries` before them.
    pub fn with<'b>(
        &'b self,
        entries: capnp::struct_list::Reader<'b, catalog_entry::Owned>,
    ) -> Result<Programs<'b>, Refused> {
        let given = entries
            .iter()
            .map(|entry| Program::new(entry.get_manifest(), Some(entry.get_image())))
            .collect::<Option<_>>()
            .ok_or_else(|| refused("malformed: a manifest, or too long a one"))?;
        Ok(Programs {
            given,
            boot: self.boot.clone(),
        })
    }

    /// The first one named `name`.
    pub fn find(&self, name: &str) -> Result<Program<'a>, Refused> {
        let mut programs = self.given.iter().chain(&self.boot);
        let program = programs.find(|program| program.name == name);
        program
            .copied()
            .ok_or_else(|| refused(alloc::format!("no program {name}")))
    }

    /// What those that drive devices declare, of those that came with the boot image.
    /// TODO: the call's too, once whoever starts one gets its image with it.
    pub fn drivers(&self) -> impl Iterator<Item = manifest::Reader<'a>> {
        let manifests = self.boot.iter().map(|program| program.manifest);
        manifests.filter(|manifest| manifest.get_drives().is_ok_and(|names| !names.is_empty()))
    }

    /// The one program of the call's that serves `interface` and needs no arguments, and
    /// the name of its export that does. None if there is none, and an error if there are
    /// several.
    pub fn given_serving(&self, interface: u64) -> Option<Serving<'a>> {
        only(serving(self.given.iter().copied(), interface))
    }

    /// The same of those that came with the boot image, but for those that have the name of
    /// one of the call's.
    pub fn boot_serving(&self, interface: u64) -> Option<Serving<'a>> {
        let is_named = |name| self.given.iter().any(|program| program.name == name);
        let boot = self.boot.iter().copied();
        only(serving(
            boot.filter(|program| !is_named(program.name)),
            interface,
        ))
    }
}

/// A program that serves an interface and the name of its export that does, or why none can
/// be chosen.
pub type Serving<'a> = Result<(Program<'a>, &'a str), &'static str>;

/// Each export of `programs` that serves `interface`, of those that need no arguments.
fn serving<'a>(
    programs: impl Iterator<Item = Program<'a>>,
    interface: u64,
) -> impl Iterator<Item = (Program<'a>, &'a str)> {
    let programs = programs.filter(|program| !program.needs_arguments());
    programs.flat_map(move |program| {
        let exports = program.exports_serving(interface);
        exports.map(move |export| (program, export))
    })
}

/// The only one of `candidates`, or an error if there are several; none if there is none.
fn only<T>(mut candidates: impl Iterator<Item = T>) -> Option<Result<T, &'static str>> {
    let first = candidates.next()?;
    Some(match candidates.next() {
        None => Ok(first),
        Some(_) => Err("several exports of programs serve it"),
    })
}
