//! What the schemas define, read from the schema compiler's request, with
//! the path of the Rust module capnpc writes for each.

use std::collections::BTreeMap;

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
    /// In snake case: `log`.
    pub name: String,
    /// By ordinal.
    pub methods: Vec<Method>,
}

pub struct Method {
    /// In snake case.
    pub name: String,
    /// The modules of its params and results structs.
    pub params: String,
    pub results: String,
}

/// A struct, with its fields that are capabilities.
pub struct Struct {
    /// Its module.
    pub path: String,
    pub capabilities: Vec<CapabilityField>,
}

pub struct CapabilityField {
    /// In snake case.
    pub name: String,
    /// Which of the struct's pointers it is.
    pub index: u32,
}

impl Schemas {
    pub fn read(request: code_generator_request::Reader) -> Self {
        let nodes = request.get_nodes().unwrap();
        let paths = paths(request);
        let mut interfaces = Vec::new();
        for node in nodes {
            if let node::Which::Interface(interface) = node.which().unwrap() {
                interfaces.push(read_interface(node, interface, &paths));
            }
        }

        // The structs of methods are under their interface, not in a scope.
        let mut paths = paths;
        for interface in nodes {
            let node::Which::Interface(methods) = interface.which().unwrap() else {
                continue;
            };
            for method in methods.get_methods().unwrap() {
                let base = &paths[&interface.get_id()];
                let name = snake(method.get_name().unwrap().to_str().unwrap());
                let (params, results) = (
                    format!("{base}::{name}_params"),
                    format!("{base}::{name}_results"),
                );
                paths
                    .entry(method.get_param_struct_type())
                    .or_insert(params);
                paths
                    .entry(method.get_result_struct_type())
                    .or_insert(results);
            }
        }

        let mut structs = Vec::new();
        for node in nodes {
            let node::Which::Struct(structure) = node.which().unwrap() else {
                continue;
            };
            let fields = structure.get_fields().unwrap();
            let capabilities: Vec<_> = fields.iter().filter_map(capability_field).collect();
            if !capabilities.is_empty() {
                structs.push(Struct {
                    path: paths[&node.get_id()].clone(),
                    capabilities,
                });
            }
        }
        Schemas {
            interfaces,
            structs,
        }
    }
}

/// The module of every node with a name of its own, by id.
fn paths(request: code_generator_request::Reader) -> BTreeMap<u64, String> {
    let nodes = request.get_nodes().unwrap();
    let mut paths = BTreeMap::new();
    let mut open = Vec::new();
    for file in request.get_requested_files().unwrap() {
        // `system/log.capnp` is `log_capnp`.
        let name = file.get_filename().unwrap().to_str().unwrap();
        let name = name.rsplit('/').next().unwrap().replace('.', "_");
        open.push((file.get_id(), format!("crate::{name}")));
    }
    while let Some((id, path)) = open.pop() {
        if let Some(node) = nodes.iter().find(|node| node.get_id() == id) {
            for nested in node.get_nested_nodes().unwrap() {
                let name = snake(nested.get_name().unwrap().to_str().unwrap());
                open.push((nested.get_id(), format!("{path}::{name}")));
            }
        }
        paths.insert(id, path);
    }
    paths
}

fn read_interface(
    node: node::Reader,
    interface: node::interface::Reader,
    paths: &BTreeMap<u64, String>,
) -> Interface {
    let display_name = node.get_display_name().unwrap().to_str().unwrap();
    // TODO: interfaces that extend others: a server gets calls with the id of
    // whichever interface has the method.
    assert!(
        interface.get_superclasses().unwrap().is_empty(),
        "{display_name}: extending interfaces isn't supported"
    );

    let base = &paths[&node.get_id()];
    let mut methods = Vec::new();
    for method in interface.get_methods().unwrap() {
        let name = snake(method.get_name().unwrap().to_str().unwrap());
        // A struct written out beside the interface, or the method's own.
        let path = |id, end| match paths.get(&id) {
            Some(path) => path.clone(),
            None => format!("{base}::{name}_{end}"),
        };
        let params = path(method.get_param_struct_type(), "params");
        let results = path(method.get_result_struct_type(), "results");
        methods.push(Method {
            name,
            params,
            results,
        });
    }

    let name = display_name.rsplit([':', '.']).next().unwrap();
    Interface {
        id: node.get_id(),
        display_name: display_name.to_owned(),
        name: snake(name),
        methods,
    }
}

/// `field` if it is a capability: of an interface, or of any kind.
fn capability_field(field: field::Reader) -> Option<CapabilityField> {
    let field::Which::Slot(slot) = field.which().unwrap() else {
        return None;
    };
    let is_capability = match slot.get_type().unwrap().which().unwrap() {
        type_::Which::Interface(_) => true,
        type_::Which::AnyPointer(kind) => match kind.which().unwrap() {
            type_::any_pointer::Which::Unconstrained(kind) => matches!(
                kind.which().unwrap(),
                type_::any_pointer::unconstrained::Which::Capability(())
            ),
            _ => false,
        },
        _ => false,
    };
    if !is_capability {
        return None;
    }

    let name = field.get_name().unwrap().to_str().unwrap();
    // TODO: in a union, where setting one also says which it is.
    assert!(
        field.get_discriminant_value() == field::NO_DISCRIMINANT,
        "{name}: a capability in a union isn't supported"
    );
    Some(CapabilityField {
        name: snake(name),
        index: slot.get_offset(),
    })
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
