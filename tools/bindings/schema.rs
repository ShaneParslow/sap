//! What schemas define, read from the schema compiler's request, with the path
//! of the Rust module capnpc writes for each.

use std::collections::{BTreeMap, BTreeSet};

use capnp::schema_capnp::{code_generator_request, field, node, type_};

/// Every interface and struct of the schemas.
pub struct Schemas {
    pub interfaces: Vec<Interface>,
    pub structs: Vec<Struct>,
}

/// An interface.
pub struct Interface {
    pub id: u64,
    /// As the schema names it: `system/log.capnp:Log`.
    pub display_name: String,
    /// Its module: `log`.
    pub name: String,
    /// By ordinal.
    pub methods: Vec<Method>,
}

pub struct Method {
    /// Its function: `child`.
    pub name: String,
    /// The modules of its params and results structs.
    pub params: String,
    pub results: String,
}

/// A struct, with the fields that capnpc leaves accessors out for.
pub struct Struct {
    /// Its module.
    pub path: String,
    /// Those that are capabilities.
    pub capabilities: Vec<PointerField>,
    /// Those of any type (`AnyPointer`), which have accessors, but none that
    /// keep the capabilities in them.
    pub opaque: Vec<PointerField>,
}

pub struct PointerField {
    /// In snake case.
    pub name: String,
    /// Which of the struct's pointers it is.
    pub index: u32,
}

impl Schemas {
    /// What the files the schema compiler was asked for define; their modules
    /// are in the module `parent`.
    pub fn read(request: code_generator_request::Reader, parent: &str) -> Self {
        let modules = Modules::read(request, parent);
        let mut interfaces = Vec::new();
        let mut structs = Vec::new();
        for node in request.get_nodes().unwrap() {
            // The request also describes what those files import.
            if !modules.requested.contains(&node.get_id()) {
                continue;
            }
            match node.which().unwrap() {
                node::Which::Interface(interface) => {
                    interfaces.push(read_interface(node, interface, &modules));
                }
                node::Which::Struct(structure) => {
                    structs.extend(read_struct(node, structure, &modules));
                }
                _ => {}
            }
        }
        Schemas {
            interfaces,
            structs,
        }
    }
}

/// The Rust modules of files, structs and interfaces.
struct Modules {
    /// Each one's path, by its id.
    paths: BTreeMap<u64, String>,
    /// The ids of those the requested files define.
    requested: BTreeSet<u64>,
}

impl Modules {
    /// Those of the requested files, which are in the module `parent`, and of
    /// the files they import, which are `sap-interfaces`'.
    fn read(request: code_generator_request::Reader, parent: &str) -> Self {
        let mut modules = Modules {
            paths: BTreeMap::new(),
            requested: BTreeSet::new(),
        };
        let files = request.get_requested_files().unwrap();
        for file in files {
            let module = file_module(file.get_filename().unwrap());
            modules.add(request, file.get_id(), format!("{parent}::{module}"));
        }
        modules.requested = modules.paths.keys().copied().collect();

        for import in files.iter().flat_map(|file| file.get_imports().unwrap()) {
            if !modules.requested.contains(&import.get_id()) {
                let module = file_module(import.get_name().unwrap());
                modules.add(
                    request,
                    import.get_id(),
                    format!("sap_interfaces::{module}"),
                );
            }
        }
        modules
    }

    /// Add the node `id`, whose module is `path`, and everything in it.
    fn add(&mut self, request: code_generator_request::Reader, id: u64, path: String) {
        let mut nodes = request.get_nodes().unwrap().iter();
        // An import nothing is used from isn't described.
        if let Some(node) = nodes.find(|node| node.get_id() == id) {
            for nested in node.get_nested_nodes().unwrap() {
                let name = module_name(nested.get_name().unwrap().to_str().unwrap());
                self.add(request, nested.get_id(), format!("{path}::{name}"));
            }
            if let node::Which::Interface(interface) = node.which().unwrap() {
                self.add_methods(request, interface, &path);
            }
        }
        self.paths.insert(id, path);
    }

    /// Add the params and results that the methods of `interface`, whose module
    /// is `path`, define themselves. Those aren't in any scope, unlike a struct
    /// written out somewhere.
    fn add_methods(
        &mut self,
        request: code_generator_request::Reader,
        interface: node::interface::Reader,
        path: &str,
    ) {
        for method in interface.get_methods().unwrap() {
            let name = snake(method.get_name().unwrap().to_str().unwrap());
            for (id, end) in [
                (method.get_param_struct_type(), "params"),
                (method.get_result_struct_type(), "results"),
            ] {
                let mut nodes = request.get_nodes().unwrap().iter();
                let node = nodes.find(|node| node.get_id() == id).unwrap();
                if node.get_scope_id() == 0 {
                    self.paths.insert(id, format!("{path}::{name}_{end}"));
                }
            }
        }
    }
}

/// The module of a schema file: `log_capnp` for `system/log.capnp`.
fn file_module(path: capnp::text::Reader) -> String {
    let name = path.to_str().unwrap().rsplit('/').next().unwrap();
    name.replace('.', "_")
}

fn read_interface(
    node: node::Reader,
    interface: node::interface::Reader,
    modules: &Modules,
) -> Interface {
    let display_name = node.get_display_name().unwrap().to_str().unwrap();
    // TODO: interfaces that extend others: a server gets calls with the id of
    // whichever interface has the method.
    assert!(
        interface.get_superclasses().unwrap().is_empty(),
        "{display_name}: extending interfaces isn't supported"
    );

    let mut methods = Vec::new();
    for method in interface.get_methods().unwrap() {
        methods.push(Method {
            name: module_name(method.get_name().unwrap().to_str().unwrap()),
            params: modules.paths[&method.get_param_struct_type()].clone(),
            results: modules.paths[&method.get_result_struct_type()].clone(),
        });
    }

    let name = display_name.rsplit([':', '.']).next().unwrap();
    Interface {
        id: node.get_id(),
        display_name: display_name.to_owned(),
        name: module_name(name),
        methods,
    }
}

/// The struct `node`, if it has fields capnpc leaves accessors out for.
fn read_struct(
    node: node::Reader,
    structure: node::struct_::Reader,
    modules: &Modules,
) -> Option<Struct> {
    let mut capabilities = Vec::new();
    let mut opaque = Vec::new();
    for field in structure.get_fields().unwrap() {
        match kind(field) {
            Some(Kind::Capability) => capabilities.push(pointer_field(field)),
            Some(Kind::Opaque) => opaque.push(pointer_field(field)),
            None => {}
        }
    }
    (!capabilities.is_empty() || !opaque.is_empty()).then(|| Struct {
        path: modules.paths[&node.get_id()].clone(),
        capabilities,
        opaque,
    })
}

/// A kind of field that capnpc leaves accessors out for.
enum Kind {
    /// A capability, of an interface or of any kind.
    Capability,
    /// Anything a pointer can be to.
    Opaque,
}

fn kind(field: field::Reader) -> Option<Kind> {
    use type_::any_pointer::{Which::Unconstrained, unconstrained};

    let field::Which::Slot(slot) = field.which().unwrap() else {
        return None;
    };
    match slot.get_type().unwrap().which().unwrap() {
        type_::Which::Interface(_) => Some(Kind::Capability),
        type_::Which::AnyPointer(any) => match any.which().unwrap() {
            Unconstrained(kind) => match kind.which().unwrap() {
                unconstrained::Which::Capability(()) => Some(Kind::Capability),
                unconstrained::Which::AnyKind(()) => Some(Kind::Opaque),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn pointer_field(field: field::Reader) -> PointerField {
    let field::Which::Slot(slot) = field.which().unwrap() else {
        unreachable!("a pointer field has a slot");
    };
    let name = field.get_name().unwrap().to_str().unwrap();
    // TODO: in a union, where setting one also says which it is.
    assert!(
        field.get_discriminant_value() == field::NO_DISCRIMINANT,
        "{name}: a capability, or a field of any type, in a union isn't supported"
    );
    PointerField {
        name: snake(name),
        index: slot.get_offset(),
    }
}

/// The keywords capnpc doesn't name a module after.
const KEYWORDS: &[&str] = &[
    "abstract", "alignof", "as", "be", "become", "box", "break", "const", "continue", "crate",
    "do", "else", "enum", "extern", "false", "final", "fn", "for", "if", "impl", "in", "let",
    "loop", "macro", "match", "mod", "move", "mut", "offsetof", "once", "override", "priv", "proc",
    "pub", "pure", "ref", "return", "self", "sizeof", "static", "struct", "super", "trait", "true",
    "type", "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// The module capnpc writes for `name`: in snake case, and `ref_` for `Ref`.
fn module_name(name: &str) -> String {
    let mut name = snake(name);
    if KEYWORDS.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

/// `MemoryAccount` or `memoryAccount` as `memory_account`.
fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}
