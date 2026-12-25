//! The bootstrap messages of the programs that start first, written at build
//! time: the memory manager's; the supervisor's, whose composition is
//! the resolver alone, given the boot request to resolve; and the loader's.

use std::path::Path;

use capnp::message::{Builder, HeapAllocator};

use crate::component_capnp::manifest;
use crate::components::loader_capnp::loader_bootstrap as loader;
use crate::components::memory_capnp::memory_bootstrap as memory;
use crate::components::resolver_capnp::resolver_bootstrap;
use crate::components::supervisor_capnp::supervisor_bootstrap as supervisor;
use crate::resolver_capnp::request;
use crate::supervisor_capnp::{OnEnd, component};
use crate::{flat, read_flat};

/// The program that decides what else runs.
const RESOLVER: &str = "resolver";

/// A program that can be started.
pub struct Program {
    /// Its crate's name.
    pub name: String,
    /// The BLAKE3 hash of its image.
    pub image_hash: [u8; 32],
    pub image: Vec<u8>,
    /// What it declares, and which image is its, as a flat message in canonical form: its
    /// hash is the program's.
    pub manifest: Vec<u8>,
}

impl Program {
    /// The program `name` with `image`, and with what it `declared`
    /// (`declarations::declared`).
    pub fn new(name: &str, image: Vec<u8>, declared: &[u8]) -> Program {
        let image_hash = *blake3::hash(&image).as_bytes();
        let mut message = builder(1 << 15);
        read_flat(declared, |declared| {
            let declared = declared.get_root::<manifest::Reader>().unwrap();
            message.set_root(declared).unwrap();
        });
        let mut manifest = message.get_root::<manifest::Builder>().unwrap();
        manifest.set_image_hash(&image_hash);
        Program {
            name: name.into(),
            image_hash,
            image,
            manifest: canonical(&flat(&message, name)),
        }
    }
}

/// A builder whose message stays in one segment up to `bytes` long.
fn builder(bytes: usize) -> Builder<HeapAllocator> {
    let words = u32::try_from(bytes.div_ceil(8)).unwrap();
    Builder::new(HeapAllocator::new().first_segment_words(words))
}

/// The memory manager's bootstrap message, for a process whose first import
/// is the endpoint to serve on and whose others are the RAM.
pub fn memory_bootstrap() -> Vec<u8> {
    let mut message = builder(1 << 10);
    let mut root = message.init_root::<memory::Builder>();
    root.set_endpoint(0);
    root.set_ram(1);
    flat(&message, "the memory manager's bootstrap")
}

/// The supervisor's bootstrap message, for a process whose imports are the ASID
/// pool, the memory manager's status, the machine's devices, its own endpoint, the
/// loader's notification, and the loader's account with its control. Its own composition
/// is the resolver, which knows `programs`, and adds what the boot request `request`
/// wants to it.
pub fn supervisor_bootstrap(programs: &[Program], request: &Request) -> Vec<u8> {
    let resolver = programs
        .iter()
        .find(|program| program.name == RESOLVER)
        .expect("the resolver is among the programs");
    let resolver_message = resolver_bootstrap(programs, request);

    let mut message = builder(resolver_message.len() + (1 << 16));
    let mut root = message.init_root::<supervisor::Builder>();
    root.set_asid_pool(0);
    root.set_memory_status(1);
    root.set_machine(2);
    root.set_endpoint(3);
    root.set_loader(4);
    root.set_loaders_account(5);
    root.set_loaders_control(6);

    let components = root.reborrow().init_composition().init_components(1);
    fill_resolver(components.get(0), resolver, &resolver_message);

    read_flat(&request.0, |request| {
        let request = request.get_root::<request::Reader>().unwrap();
        root.set_grants(request.get_grants().unwrap()).unwrap();
    });

    flat(&message, "the supervisor's bootstrap")
}

/// The loader's bootstrap message, for a process whose imports are the supervisor's
/// `Loading`, the notification that this signals, and the ASID pool: it can start
/// `programs`.
pub fn loader_bootstrap(programs: &[Program]) -> Vec<u8> {
    let images: usize = programs.iter().map(|program| program.image.len()).sum();
    let mut message = builder(images + (1 << 16));
    let mut root = message.init_root::<loader::Builder>();
    root.set_loading(0);
    root.set_signal(1);
    root.set_asid_pool(2);

    let mut list = root.init_programs(programs.len() as u32);
    for (i, program) in programs.iter().enumerate() {
        let mut out = list.reborrow().get(i as u32);
        out.set_name(program.name.as_str());
        out.set_hash(&program.image_hash);
        out.set_image(&program.image);
    }
    flat(&message, "the loader's bootstrap")
}

/// Write the resolver, as a component of the supervisor's composition, into
/// `out`: limits and exports as it declares them, and the capabilities its
/// bootstrap message `bootstrap` counts on.
fn fill_resolver(mut out: component::Builder, resolver: &Program, bootstrap: &[u8]) {
    out.set_name(RESOLVER);
    out.set_image_hash(&resolver.image_hash);
    out.set_bootstrap(bootstrap);
    // It serves for as long as the supervisor runs, but may fail without
    // ending it.
    out.set_on_end(OnEnd::Forget);

    read_flat(&resolver.manifest, |manifest| {
        let manifest = manifest.get_root::<manifest::Reader>().unwrap();
        out.set_limits(manifest.get_limits().unwrap()).unwrap();
        out.set_exports(manifest.get_exports().unwrap()).unwrap();
        out.set_takes_channels(manifest.get_takes_channels());
        out.set_finishes(manifest.get_finishes());
        out.set_format(manifest.get_format());
        let mut parameters = out.reborrow().init_parameters();
        parameters.set_as(manifest.get_parameters()).unwrap();
    });

    // In the order `resolver_bootstrap` numbers them.
    let mut imports = out.init_imports(2);
    let mut compositions = imports.reborrow().get(0).init_held();
    compositions.set_name("compositions");
    imports.get(1).set_serve(());
}

/// The resolver's bootstrap message: the manifests of `programs`, and what
/// `request` wants.
fn resolver_bootstrap(programs: &[Program], request: &Request) -> Vec<u8> {
    let mut message = builder(1 << 19);
    let mut root = message.init_root::<resolver_bootstrap::Builder>();
    root.set_compositions(0);
    root.set_endpoint(1);

    let mut list = root.reborrow().init_programs(programs.len() as u32);
    for (i, program) in programs.iter().enumerate() {
        read_flat(&program.manifest, |manifest| {
            let manifest = manifest.get_root::<manifest::Reader>().unwrap();
            list.set_with_caveats(i as u32, manifest).unwrap();
        });
    }

    // Without the grants: they are for the supervisor, which gives out
    // nothing because the resolver says so.
    read_flat(&request.0, |request| {
        let request = request.get_root::<request::Reader>().unwrap();
        let components = request.get_components().unwrap();
        root.init_request().set_components(components).unwrap();
    });
    flat(&message, "the resolver's bootstrap")
}

/// The boot request: what to run (`Request` in
/// `interfaces/system/resolver.capnp`), as a flat message.
pub struct Request(Vec<u8>);

impl Request {
    /// The request that runs `program` alone, and ends with it.
    pub fn one(program: &str) -> Request {
        let mut message = builder(1 << 12);
        let mut root = message.init_root::<request::Builder>();

        let mut component = root.reborrow().init_components(1).get(0);
        component.set_name(program);
        component.set_program(program);
        component.set_on_end(OnEnd::EndComposition);

        let mut grant = root.init_grants(1).get(0);
        grant.set_component(program);
        grant.set_held("endComposition");
        Request(flat(&message, "the boot request"))
    }

    /// The constant `request` in the request file `file`, with each
    /// component's settings evaluated from the constant it names. Request
    /// files import the system's schemas from `interfaces` (`/system/...`)
    /// and programs' from `user` (`/programs/<name>/<name>.capnp`).
    pub fn read(file: &Path, interfaces: &Path, user: &Path) -> Request {
        let written = evaluate(file, "request", interfaces, user);
        let mut message = builder(1 << 19);
        let mut root = message.init_root::<request::Builder>();
        read_flat(&written, |written| {
            let written = written.get_root::<request::Reader>().unwrap();
            root.set_grants(written.get_grants().unwrap()).unwrap();

            let wanted = written.get_components().unwrap();
            let mut list = root.init_components(wanted.len());
            for (i, wanted) in wanted.iter().enumerate() {
                let mut out = list.reborrow().get(i as u32);
                out.set_name(wanted.get_name().unwrap());
                out.set_program(wanted.get_program().unwrap());
                out.set_on_end(wanted.get_on_end().unwrap());
                out.set_routes(wanted.get_routes().unwrap()).unwrap();

                let constant = wanted.get_settings_constant().unwrap();
                let constant = constant.to_str().unwrap();
                if !constant.is_empty() {
                    let settings = evaluate(file, constant, interfaces, user);
                    out.set_settings(&canonical(&settings));
                }
            }
        });
        Request(flat(&message, "the boot request"))
    }
}

/// Evaluate `constant` in the schema file `file` with the schema compiler,
/// as a flat message.
fn evaluate(file: &Path, constant: &str, interfaces: &Path, user: &Path) -> Vec<u8> {
    let output = std::process::Command::new("capnp")
        .args(["eval", "-b", "-I"])
        .arg(interfaces)
        .arg("-I")
        .arg(user)
        .arg(file)
        .arg(constant)
        .output()
        .expect("running capnp eval");
    assert!(
        output.status.success(),
        "capnp eval {} {constant}: {}",
        file.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    let options = capnp::message::ReaderOptions::new();
    let message = capnp::serialize::read_message(&mut &output.stdout[..], options).unwrap();
    let segments = message.into_segments();
    use capnp::message::ReaderSegments;
    assert_eq!(segments.len(), 1, "{constant}: one segment");
    segments.get_segment(0).unwrap().to_vec()
}

/// `message`, a flat message, in canonical form: the resolver reads settings only so
/// (`Wanted.settings`), and what a manifest's hash is of has to be the same everywhere.
fn canonical(message: &[u8]) -> Vec<u8> {
    let words = read_flat(message, |message| message.canonicalize().unwrap());
    capnp::Word::words_to_bytes(&words).to_vec()
}
