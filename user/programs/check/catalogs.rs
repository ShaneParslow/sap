//! Programs that a call on the resolver brings with it (`CatalogEntry` in
//! `interfaces/system/resolver.capnp`): it plans with them as with those that came with
//! the boot image, and before them. Their manifests are whatever the caller says.

use alloc::string::String;

use capnp::struct_list;
use capnp::traits::HasStructSize;
use sap_interfaces::component_capnp::manifest;
use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::native_capnp::{self, native};
use sap_interfaces::resolver_capnp::{catalog_entry, request};
use sap_interfaces::rpc::restartable;
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_process::parent;
use sap_rpc::Exception;
use sap_rt::{account, println, slots};

use crate::Env;
use crate::channels::wait_until_used;
use crate::components::peer_capnp::peer_bootstrap;
use crate::processes::{Ended, compose, count, enact, stop, wait};
use crate::resolver::{Service, describe_probe, resolve_nothing, resolve_with};

/// An interface that no program of the boot image serves.
const INTERFACE: u64 = 0xf00d;

/// What the manifest of a program of these checks says. Its image is `peer`'s, whatever
/// it is called.
#[derive(Clone, Copy)]
struct Declares<'a> {
    name: &'a str,
    image_hash: &'a [u8],
    /// Its image, among what is passed for the composition.
    image: u32,
    /// What it imports besides its endpoint, if anything.
    imports: Option<u64>,
    /// The name of its export, and its interface.
    exports: (&'a str, u64),
    /// More words than its bootstrap struct has.
    more_words: u16,
}

impl Declares<'_> {
    fn write(&self, mut entry: catalog_entry::Builder) {
        entry.set_image(self.image);
        let mut manifest = entry.init_manifest();
        manifest.set_name(self.name);
        manifest.set_image_hash(self.image_hash);

        let size = peer_bootstrap::Builder::STRUCT_SIZE;
        manifest.set_data_words(size.data + self.more_words);
        manifest.set_pointers(size.pointers);
        self.write_imports(manifest.reborrow());

        let mut export = manifest.reborrow().init_exports(1).get(0);
        export.set_name(self.exports.0);
        export.set_interface(self.exports.1);
        manifest.set_takes_channels(true);

        manifest.set_format(native_capnp::FORMAT);
        let mut native: native::Builder = manifest.reborrow().init_parameters().init_as();
        native.set_stack_pages(4);

        let mut limits = manifest.init_limits();
        limits.set_priority(255);
        let mut memory = limits.init_memory();
        memory.set_reservation(2 << 20);
        memory.set_limit(2 << 20);
    }

    fn write_imports(&self, manifest: manifest::Builder) {
        let mut imports = manifest.init_imports(1 + u32::from(self.imports.is_some()));
        let mut endpoint = imports.reborrow().get(0);
        endpoint.set_field("endpoint");
        endpoint.set_serves(());

        if let Some(interface) = self.imports {
            // Where nothing reads it in the mode that these run in.
            let mut other = imports.get(1);
            other.set_field("other");
            other.set_offset(3);
            other.set_interface(interface);
        }
    }
}

/// Write `programs` as the ones a call brings.
fn write(mut entries: struct_list::Builder<catalog_entry::Owned>, programs: &[Declares]) {
    for (i, program) in programs.iter().enumerate() {
        program.write(entries.reborrow().get(i as u32));
    }
}

/// Resolve what `describe` asks for, with `programs`, into a composition that is passed
/// `passed`: its two capabilities, and what the resolver said.
fn resolve(
    info: &Env,
    passed: &[usize],
    programs: &[Declares],
    describe: impl FnOnce(request::Builder),
) -> ((usize, usize), Result<(), Exception>) {
    let composition = compose(info, passed).expect("compose");
    let resolved = resolve_with(info, composition.0, |mut params| {
        let count = programs.len() as u32;
        write(params.reborrow().init_programs(count), programs);
        describe(params.init_request());
    });
    (composition, resolved)
}

/// A request for the program `name` alone, whose end is the composition's.
fn alone(name: &str) -> impl FnOnce(request::Builder) {
    move |request| {
        let mut component = request.init_components(1).get(0);
        component.set_name("alone");
        component.set_program(name);
        component.set_on_end(OnEnd::EndComposition);
    }
}

/// `peer`'s image with another hash is in the blob `image`.
pub fn check_catalogs(info: &Env, image: usize, image_hash: &[u8]) {
    let before = account::usage(info.account).expect("check's account").used;
    let peer = Declares {
        name: "peer",
        image_hash,
        image: 0,
        imports: None,
        exports: ("service", INTERFACE),
        more_words: 0,
    };

    // The program that serves the probe is the call's `peer`: the resolver tells the hash
    // of the image to nobody, but the wrong one isn't started.
    let served = |request: request::Builder| {
        describe_probe(request, Service::ExportOf("server"), true);
    };
    let as_probe_wants = Declares {
        exports: ("service", restartable::INTERFACE),
        ..peer
    };
    let programs = [as_probe_wants];
    let ((compositions, handle), resolved) = resolve(info, &[image], &programs, served);
    assert_eq!(resolved, Ok(()));
    assert_eq!(enact(compositions), Ok(()));
    assert_eq!(wait(handle), Ok(Ended::Exited(1)), "it was called once");
    slots::free_range(compositions, 2);

    let wrong = Declares {
        image_hash: &[7; 32],
        ..peer
    };
    let ((compositions, handle), resolved) = resolve(info, &[image], &[wrong], alone("peer"));
    assert_eq!(resolved, Ok(()));
    assert_eq!(enact(compositions), Ok(()));
    let why = StartFailure::BadSource;
    assert_eq!(wait(handle), Ok(Ended::NotStarted(why)));
    slots::free_range(compositions, 2);

    check_plans(info, image, peer);
    wait_until_used(info, before);

    // The resolver is well.
    assert!(count(info.restartable).is_ok());
    assert!(resolve_nothing(info, info.log).is_err());
    println!("the resolver plans with the programs a call brings, before those of the boot image");
}

/// What is planned to serve an interface, and manifests that can't be planned with.
fn check_plans(info: &Env, image: usize, peer: Declares) {
    let asks = Declares {
        name: "asks",
        imports: Some(INTERFACE),
        exports: ("asks", 0),
        ..peer
    };
    let serves = Declares {
        name: "serves",
        ..peer
    };
    let too_long: String = "e".repeat(parent::MAX_NAME + 1);
    let malformed = "malformed: a manifest, or too long a one";

    let cases: [(&[Declares], Result<(), &str>); 7] = [
        (&[asks, serves], Ok(())),
        (
            &[asks],
            Err("alone.other: nothing serves it (interface 0xf00d)"),
        ),
        (
            &[asks, serves, peer],
            Err("alone.other: several exports of programs serve it (interface 0xf00d)"),
        ),
        (
            &[
                Declares {
                    more_words: 0xff00,
                    ..asks
                },
                serves,
            ],
            Err("alone: too large a bootstrap struct"),
        ),
        (
            &[Declares {
                exports: (&too_long, 0),
                ..asks
            }],
            Err(malformed),
        ),
        (
            &[
                asks,
                Declares {
                    name: &too_long,
                    ..serves
                },
            ],
            Err(malformed),
        ),
        (
            // Nobody passed its image.
            &[Declares { image: 1, ..asks }, serves],
            Err("adding alone: malformed, or more than it may have"),
        ),
    ];
    for (programs, expected) in cases {
        let ((compositions, handle), resolved) = resolve(info, &[image], programs, alone("asks"));
        assert_eq!(resolved, expected.map_err(Exception::failed));
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
        slots::free_range(compositions, 2);
    }
}
