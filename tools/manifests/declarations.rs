//! Reading what programs declare about themselves: the annotations of
//! `interfaces/system/component.capnp`, and of `native.capnp`, on each program's bootstrap
//! struct, made into its manifest (`Manifest` there), which the resolver reads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use capnp::message::{Builder, HeapAllocator, ReaderOptions};
use capnp::schema_capnp::{code_generator_request, field, node, type_, value};
use capnp::traits::HasTypeId;

use crate::component_capnp::{account_terms, declared_export, import, limits, manifest};
use crate::flat;
use crate::native_capnp::native;

/// What the display names of declarations start with: the annotations of these files.
const ANNOTATIONS: [&str; 3] = [
    "system/component.capnp:",
    "system/devicetree.capnp:",
    "system/native.capnp:",
];

/// What the schema compiler knows: every declaration of the schemas it was
/// given.
struct Schemas<'a> {
    nodes: Vec<node::Reader<'a>>,
    /// Each declaration's id, by its display name
    /// ("system/log.capnp:Log").
    ids: HashMap<&'a str, u64>,
    /// The names of the annotations that are declarations, by id.
    annotations: HashMap<u64, &'a str>,
}

impl<'a> Schemas<'a> {
    fn new(request: code_generator_request::Reader<'a>) -> Self {
        let nodes: Vec<node::Reader> = request.get_nodes().unwrap().iter().collect();
        let ids: HashMap<&str, u64> = nodes
            .iter()
            .map(|node| (display_name(node), node.get_id()))
            .collect();
        let annotations = nodes
            .iter()
            .filter(|node| matches!(node.which(), Ok(node::Annotation(_))))
            .filter_map(|node| {
                let mut files = ANNOTATIONS.iter();
                let name = files.find_map(|file| display_name(node).strip_prefix(file))?;
                Some((node.get_id(), name))
            })
            .collect();
        Schemas {
            nodes,
            ids,
            annotations,
        }
    }

    /// The type id of the interface named `name`; 0, for unchecked, without a name.
    fn interface(&self, name: &str) -> u64 {
        if name.is_empty() {
            return 0;
        }
        let id = self.ids.get(name);
        let id = *id.unwrap_or_else(|| panic!("no interface {name}"));
        let mut nodes = self.nodes.iter();
        let node = nodes.find(|node| node.get_id() == id).unwrap();
        assert!(
            matches!(node.which(), Ok(node::Interface(_))),
            "{name} isn't an interface"
        );
        id
    }

    /// Those of `list` that are declarations: each one's name and value.
    fn declarations(
        &self,
        list: capnp::struct_list::Reader<'a, capnp::schema_capnp::annotation::Owned>,
    ) -> Vec<(&'a str, value::Reader<'a>)> {
        list.iter()
            .filter_map(|annotation| {
                let name = self.annotations.get(&annotation.get_id())?;
                Some((*name, annotation.get_value().unwrap()))
            })
            .collect()
    }
}

fn display_name<'a>(node: &node::Reader<'a>) -> &'a str {
    node.get_display_name().unwrap().to_str().unwrap()
}

/// The text `value` is.
fn text(value: value::Reader) -> String {
    match value.which() {
        Ok(value::Text(text)) => text.unwrap().to_str().unwrap().to_string(),
        _ => panic!("an annotation that should be text"),
    }
}

/// The schema files under `dir`, recursively.
fn schemas_in(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            schemas_in(&path, out);
        } else if path.extension().is_some_and(|e| e == "capnp") {
            out.push(path);
        }
    }
}

/// What each of the programs `names` declares about itself, by name, as flat messages:
/// manifests without an image's hash. Their schemas are in sap's sources at `sap`, and
/// `each_file` hears of every schema that was read.
pub fn declared(
    sap: &Path,
    names: &[&str],
    mut each_file: impl FnMut(&Path),
) -> HashMap<String, Vec<u8>> {
    let interfaces = sap.join("interfaces");
    let programs = sap.join("user/programs");
    let mut files = Vec::new();
    schemas_in(&interfaces, &mut files);
    for name in names {
        files.push(programs.join(name).join(format!("{name}.capnp")));
    }
    files.iter().for_each(|file| each_file(file));

    // The schema compiler's request to a code generator describes them all.
    let prefix = |dir: &Path| format!("--src-prefix={}", dir.display());
    let output = std::process::Command::new("capnp")
        .args([
            "compile",
            "-o-",
            &prefix(&interfaces),
            &prefix(&programs),
            "-I",
        ])
        .arg(&interfaces)
        .args(&files)
        .output()
        .expect("running capnp compile (is it installed?)");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "capnp compile: {errors}");
    read_request(&output.stdout)
}

/// The same from the schema compiler's request, which is `request`.
fn read_request(mut request: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(None);
    let message = capnp::serialize::read_message(&mut request, options).unwrap();
    let schemas = Schemas::new(message.get_root().unwrap());

    let mut manifests = HashMap::new();
    for node in &schemas.nodes {
        let Ok(node::Struct(structure)) = node.which() else {
            continue;
        };
        let declared = schemas.declarations(node.get_annotations().unwrap());
        let Some(&(_, program)) = declared.iter().find(|(name, _)| *name == "program") else {
            continue;
        };

        let program = text(program);
        let manifest = manifest(&schemas, display_name(node), structure, &program, &declared);
        let earlier = manifests.insert(program.clone(), manifest);
        assert!(earlier.is_none(), "{program} declared twice");
    }
    manifests
}

/// The manifest of `program`, whose bootstrap struct is `structure`, named
/// `display`, with the annotations `declared`.
fn manifest(
    schemas: &Schemas,
    display: &str,
    structure: node::struct_::Reader,
    program: &str,
    declared: &[(&str, value::Reader)],
) -> Vec<u8> {
    let mut message = Builder::new(HeapAllocator::new().first_segment_words(4096));
    let mut manifest = message.init_root::<manifest::Builder>();
    manifest.set_name(program);
    manifest.set_data_words(structure.get_data_word_count());
    manifest.set_pointers(structure.get_pointer_count());

    for (name, value) in declared {
        match *name {
            "defaultLimits" => {
                let Ok(value::Struct(limits)) = value.which() else {
                    panic!("{display}: limits")
                };
                let limits = limits.get_as::<limits::Reader>().unwrap();
                manifest.set_limits(limits).unwrap();
            }
            "parameters" => {
                let Ok(value::Struct(parameters)) = value.which() else {
                    panic!("{display}: how to start it")
                };
                manifest.set_format(native::Reader::TYPE_ID);
                let parameters = parameters.get_as::<native::Reader>().unwrap();
                let mut to = manifest.reborrow().init_parameters();
                to.set_as(parameters).unwrap();
            }
            "drives" => {
                let Ok(value::List(names)) = value.which() else {
                    panic!("{display}: what it drives")
                };
                let names = names.get_as::<capnp::text_list::Reader>().unwrap();
                manifest.set_drives(names).unwrap();
            }
            "deviceMemory" => {
                let Ok(value::Struct(terms)) = value.which() else {
                    panic!("{display}: its device's memory")
                };
                let terms = terms.get_as::<account_terms::Reader>().unwrap();
                manifest.set_device_memory(terms).unwrap();
            }
            "exports" => write_exports(schemas, display, *value, manifest.reborrow()),
            "takesChannels" => manifest.set_takes_channels(true),
            "finishes" => manifest.set_finishes(true),
            "program" => {}
            _ => panic!("{display}: ${name} isn't for a program"),
        }
    }
    write_fields(schemas, display, structure, manifest.reborrow());
    let drives = manifest.has_drives();
    let has_memory = manifest.has_device_memory();
    assert!(drives || !has_memory, "{display}: memory for no device");
    if drives {
        check_driver(schemas, display, structure, manifest.into_reader());
    }
    flat(&message, display)
}

/// Check that the program with `manifest` can be started as every driver is: that its bootstrap
/// struct, `structure`, starts as `DriverBootstrap` (`interfaces/system/device.capnp`), and that
/// it has an export for its device.
fn check_driver(
    schemas: &Schemas,
    display: &str,
    structure: node::struct_::Reader,
    manifest: manifest::Reader,
) {
    let device = schemas.interface("system/device.capnp:Device");
    let log = schemas.interface("system/log.capnp:Log");
    let imports: Vec<import::Reader> = manifest.get_imports().unwrap().iter().collect();
    let is_driver = match &imports[..] {
        [first, second, third] => {
            matches!(first.which(), Ok(import::Serves(())))
                && matches!(second.which(), Ok(import::Argument(id)) if id == device)
                && matches!(third.which(), Ok(import::Interface(id)) if id == log)
        }
        _ => false,
    };
    let offsets = imports.iter().map(|import| import.get_offset());
    let is_in_order = offsets.eq(0..3);
    assert!(
        is_driver && is_in_order,
        "{display}: not a driver's imports"
    );

    let has_matched = structure.get_fields().unwrap().iter().any(|field| {
        let is_matched = field.get_name().unwrap() == "matched";
        let Ok(field::Slot(slot)) = field.which() else {
            return false;
        };
        let kind = slot.get_type().unwrap().which().unwrap();
        is_matched && matches!(kind, type_::Text(())) && slot.get_offset() == 0
    });
    assert!(has_matched, "{display}: its first pointer isn't `matched`");

    let has_export = !manifest.get_exports().unwrap().is_empty();
    assert!(has_export, "{display}: it serves no device");
}

/// Write the exports `value` declares into `manifest`, each interface by
/// its type id.
fn write_exports(
    schemas: &Schemas,
    display: &str,
    value: value::Reader,
    manifest: manifest::Builder,
) {
    let Ok(value::List(exports)) = value.which() else {
        panic!("{display}: exports")
    };
    let exports = exports
        .get_as::<capnp::struct_list::Reader<declared_export::Owned>>()
        .unwrap();

    let mut list = manifest.init_exports(exports.len());
    for (i, export) in exports.iter().enumerate() {
        let interface = export.get_interface().unwrap().to_str().unwrap();
        let mut out = list.reborrow().get(i as u32);
        out.set_name(export.get_name().unwrap());
        out.set_interface(schemas.interface(interface));
        out.set_has_parts(export.get_has_parts());
    }
}

/// Write what the fields of `structure` declare into `manifest`: its imports,
/// in field order, and the settings that the resolver fills in.
fn write_fields(
    schemas: &Schemas,
    display: &str,
    structure: node::struct_::Reader,
    mut manifest: manifest::Builder,
) {
    let mut fields: Vec<field::Reader> = structure.get_fields().unwrap().iter().collect();
    fields.sort_by_key(|field| field.get_code_order());

    let mut imports = Vec::new();
    let mut hashes = Vec::new();
    let mut driver_lists = Vec::new();
    let mut properties = Vec::new();
    for field in fields {
        let name = field.get_name().unwrap().to_str().unwrap();
        let Ok(field::Slot(slot)) = field.which() else {
            continue;
        };
        let kind = slot.get_type().unwrap().which().unwrap();
        let declarations = schemas.declarations(field.get_annotations().unwrap());
        let is_optional = declarations.iter().any(|(name, _)| *name == "optional");
        for (annotation, value) in declarations {
            if annotation == "optional" {
                continue;
            }
            if annotation == "imageHash" {
                let is_data = matches!(kind, type_::Data(()));
                assert!(is_data, "{display}.{name}: an image's hash is Data");
                hashes.push((slot.get_offset(), text(value)));
            } else if annotation == "drivers" {
                let is_manifests = matches!(kind, type_::List(list) if is_manifest(list));
                assert!(
                    is_manifests,
                    "{display}.{name}: drivers are a List(Manifest)"
                );
                driver_lists.push(slot.get_offset() as u16);
            } else if annotation == "property" {
                let is_data = matches!(kind, type_::Data(()));
                assert!(is_data, "{display}.{name}: a property is Data");
                properties.push((slot.get_offset(), text(value)));
            } else {
                let is_index = matches!(kind, type_::Uint32(()));
                assert!(is_index, "{display}.{name}: an import is a UInt32");
                let value = match annotation {
                    "serves" => String::new(),
                    _ => text(value),
                };
                imports.push((name, slot.get_offset(), annotation, value, is_optional));
            }
        }
    }

    let mut list = manifest.reborrow().init_imports(imports.len() as u32);
    for (i, (name, offset, annotation, value, is_optional)) in imports.iter().enumerate() {
        let mut out = list.reborrow().get(i as u32);
        out.set_field(*name);
        out.set_offset(*offset);
        assert!(
            !is_optional || ["argument", "held"].contains(annotation),
            "{display}.{name}: only an argument, or what is held, is optional"
        );
        out.set_is_optional(*is_optional);
        match *annotation {
            "interface" => {
                assert!(!value.is_empty(), "{display}.{name}: which interface?");
                out.set_interface(schemas.interface(value));
            }
            "serves" => out.set_serves(()),
            "held" => out.set_held(value.as_str()),
            "argument" => out.set_argument(schemas.interface(value)),
            _ => panic!("{display}.{name}: ${annotation} isn't for a field"),
        }
    }

    if !driver_lists.is_empty() {
        manifest.set_driver_lists(&driver_lists[..]).unwrap();
    }
    let mut list = manifest.reborrow().init_properties(properties.len() as u32);
    for (i, (pointer, property)) in properties.iter().enumerate() {
        let mut out = list.reborrow().get(i as u32);
        out.set_pointer(*pointer as u16);
        out.set_property(property.as_str());
    }

    let mut list = manifest.init_image_hashes(hashes.len() as u32);
    for (i, (pointer, program)) in hashes.iter().enumerate() {
        let mut out = list.reborrow().get(i as u32);
        out.set_pointer(*pointer as u16);
        out.set_program(program.as_str());
    }
}

/// Whether the elements of `list` are manifests.
fn is_manifest(list: type_::list::Reader) -> bool {
    match list.get_element_type().unwrap().which() {
        Ok(type_::Struct(element)) => element.get_type_id() == manifest::Reader::TYPE_ID,
        _ => false,
    }
}
