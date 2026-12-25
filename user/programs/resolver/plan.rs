//! Planning: from the components a request wants to the full list to run,
//! with what each one's imports are bound to.
//!
//! An import a component declares by interface is bound to the export the
//! request names for it, if it does; else to the one planned instance that
//! serves the interface; else to the one program that does, which is planned
//! too, so dependencies pull themselves in. More than one candidate is an
//! error, not a choice.
//!
//! An argument is one particular capability that whoever starts the component
//! means, so only the request can say what it is: one it leaves out is an
//! error, even if something serves its interface, unless the program can do
//! without. In the same way a program can do without something of the supervisor's
//! that the request doesn't grant it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::component_capnp::import;
use sap_interfaces::resolver_capnp::{binding, grant, request, wanted};
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_process::parent;

use crate::catalog::{Program, Programs};
use crate::{Refused, refused, text};

/// A component the resolver will add to the composition.
pub struct Planned<'a> {
    pub name: String,
    pub program: Program<'a>,
    /// The settings the request gives it, a message of its bootstrap struct;
    /// empty for none.
    pub settings: &'a [u8],
    pub on_end: OnEnd,
    /// Imports the request binds by hand.
    bindings: Vec<Binding>,
    /// What each of its imports is bound to, in its manifest's order.
    pub routes: Vec<Route>,
}

/// An import bound by hand: `field` of the bootstrap struct is `target`.
struct Binding {
    field: String,
    target: Target,
    /// Whether the program may have no such import.
    if_declared: bool,
}

/// What the request binds an import to.
enum Target {
    /// The export `name` of `component`, or a part of it if that isn't 0.
    Export {
        component: String,
        name: String,
        part: u16,
    },
    /// A capability the composition's caller passed, by index.
    Passed(u32),
}

impl Binding {
    /// The binding `binding` describes.
    fn from_request(binding: binding::Reader) -> Result<Self, Refused> {
        let read = |field| name(field, "a route").map(String::from);

        let target = match binding.which().map_err(|_| malformed("a route"))? {
            binding::Export(export) => Target::Export {
                component: read(export.get_component())?,
                name: read(export.get_name())?,
                part: export.get_part(),
            },
            binding::Passed(index) => Target::Passed(index),
        };
        Ok(Binding {
            field: read(binding.get_field())?,
            target,
            if_declared: binding.get_if_declared(),
        })
    }
}

/// What an import is bound to.
pub enum Route {
    /// An export of another planned component, `provider` by its index in
    /// the plan.
    Export {
        provider: usize,
        name: String,
        interface: u64,
        part: u16,
    },
    /// An export of a component outside the plan, bound by hand.
    External {
        component: String,
        name: String,
        interface: u64,
        part: u16,
    },
    /// The component's own endpoint, for its exports.
    Serve,
    /// A capability the composition's caller passed, by index.
    Passed(u32),
    /// What the supervisor holds under this name.
    Held(String),
    /// The Supervisor interface.
    Supervisor,
    /// Nothing: an argument that the request leaves out, or something it doesn't grant.
    None,
}

/// What a request grants.
type Grants<'a> = capnp::struct_list::Reader<'a, grant::Owned>;

/// Refuse a request because `what` in it can't be read.
fn malformed(what: &str) -> Refused {
    refused(format!("malformed: {what}"))
}

/// The name in a request's `field`, which is of `what`. Not longer than a server
/// would hear of it (`parent::MAX_NAME`): what is made of a request repeats its names.
fn name<'a>(field: capnp::Result<capnp::text::Reader<'a>>, what: &str) -> Result<&'a str, Refused> {
    let name = text(field).ok_or_else(|| malformed(what))?;
    if name.len() > parent::MAX_NAME {
        return Err(refused(format!("too long: {what}")));
    }
    Ok(name)
}

/// Plan the components that `request` wants and everything they need, which comes
/// after them.
pub fn plan<'a>(
    programs: &Programs<'a>,
    request: request::Reader<'a>,
) -> Result<Vec<Planned<'a>>, Refused> {
    let wanted = request
        .get_components()
        .map_err(|_| malformed("components"))?;
    let grants = request.get_grants().map_err(|_| malformed("grants"))?;

    let mut planned = Vec::new();
    for component in wanted.iter() {
        planned.push(Planned::from_request(programs, component)?);
    }

    // Binding a component's imports can plan more components, bound in turn.
    let mut next = 0;
    while next < planned.len() {
        planned[next].routes = bind_imports(&mut planned, programs, grants, next)?;
        next += 1;
    }
    Ok(planned)
}

impl<'a> Planned<'a> {
    /// The component `wanted` describes, its imports not bound yet.
    fn from_request(programs: &Programs<'a>, wanted: wanted::Reader<'a>) -> Result<Self, Refused> {
        let mut bindings = Vec::new();
        for binding in wanted.get_routes().map_err(|_| malformed("routes"))? {
            bindings.push(Binding::from_request(binding)?);
        }

        let name = name(wanted.get_name(), "a name")?;
        let program = text(wanted.get_program()).ok_or_else(|| malformed("a program"))?;
        Ok(Planned {
            name: name.into(),
            program: programs.find(program)?,
            settings: wanted.get_settings().unwrap_or(&[]),
            on_end: wanted.get_on_end().unwrap_or(OnEnd::Forget),
            bindings,
            routes: Vec::new(),
        })
    }

    /// `program`, needed by a component of the plan: named after itself,
    /// with no settings, and restarted when it fails, as services are.
    fn from_program(program: Program<'a>) -> Self {
        Planned {
            name: program.name.into(),
            program,
            settings: &[],
            on_end: OnEnd::Restart,
            bindings: Vec::new(),
            routes: Vec::new(),
        }
    }

    /// Check that every binding names an argument of the program or an import
    /// it declares by interface: the kinds that can be bound by hand. One that is
    /// only for a program that declares it may name none at all.
    fn check_bindings(
        &self,
        imports: capnp::struct_list::Reader<'a, import::Owned>,
    ) -> Result<(), Refused> {
        for binding in &self.bindings {
            let field = &binding.field;
            let mut imports = imports.iter();
            let import = imports.find(|import| text(import.get_field()) == Some(field));
            let is_allowed = match import {
                Some(import) => matches!(
                    import.which(),
                    Ok(import::Interface(_) | import::Argument(_))
                ),
                None => binding.if_declared,
            };
            if !is_allowed {
                let why = format!("{}: no import {field} to bind", self.name);
                return Err(refused(why));
            }
        }
        Ok(())
    }
}

/// What each import of `planned[index]` is bound to, in its manifest's
/// order. Components planned to serve them are added to `planned`.
fn bind_imports<'a>(
    planned: &mut Vec<Planned<'a>>,
    programs: &Programs<'a>,
    grants: Grants<'a>,
    index: usize,
) -> Result<Vec<Route>, Refused> {
    let manifest = planned[index].program.manifest;
    let imports = manifest
        .get_imports()
        .map_err(|_| malformed("a manifest"))?;
    planned[index].check_bindings(imports)?;

    let mut routes = Vec::new();
    for import in imports {
        let field = text(import.get_field()).unwrap_or("?");
        let route = match import.which().map_err(|_| malformed("an import"))? {
            import::Interface(interface) => match bind_by_hand(planned, index, field, interface) {
                Some(route) => route,
                None => bind_interface(planned, programs, index, field, interface)?,
            },

            import::Argument(interface) => match bind_by_hand(planned, index, field, interface) {
                Some(route) => route,
                None if import.get_is_optional() => Route::None,
                None => {
                    let name = &planned[index].name;
                    let why = format!("{name}.{field}: an argument the request doesn't give");
                    return Err(refused(why));
                }
            },

            import::Serves(()) => Route::Serve,

            import::Held(held) => {
                let held = text(held).ok_or_else(|| malformed("a held name"))?;
                let is_granted = is_granted(grants, &planned[index].name, held);
                match held {
                    _ if import.get_is_optional() && !is_granted => Route::None,
                    "supervisor" => Route::Supervisor,
                    held => Route::Held(held.into()),
                }
            }
        };
        routes.push(route);
    }
    Ok(routes)
}

/// Whether one of `grants` is of what the supervisor holds as `held`, to `component`.
fn is_granted(grants: Grants, component: &str, held: &str) -> bool {
    grants.iter().any(|grant| {
        text(grant.get_component()) == Some(component) && text(grant.get_held()) == Some(held)
    })
}

/// What the request says the import `field` of `planned[index]` is, if it
/// says so; an export has to serve `interface`.
fn bind_by_hand(planned: &[Planned], index: usize, field: &str, interface: u64) -> Option<Route> {
    let mut bindings = planned[index].bindings.iter();
    let binding = bindings.find(|binding| binding.field == field)?;

    let (component, name, part) = match &binding.target {
        Target::Passed(index) => return Some(Route::Passed(*index)),
        Target::Export {
            component,
            name,
            part,
        } => (component, name.clone(), *part),
    };
    let provider = planned.iter().position(|p| p.name == *component);
    Some(match provider {
        Some(provider) => Route::Export {
            provider,
            name,
            interface,
            part,
        },
        None => Route::External {
            component: component.clone(),
            name,
            interface,
            part,
        },
    })
}

/// Bind the import `field` of `planned[index]`, declared by `interface`, to
/// whatever serves the interface, which is added to `planned` if it isn't
/// there.
fn bind_interface<'a>(
    planned: &mut Vec<Planned<'a>>,
    programs: &Programs<'a>,
    index: usize,
    field: &str,
    interface: u64,
) -> Result<Route, Refused> {
    match find_provider(planned, programs, interface, index) {
        Ok(Provider::Planned(provider, export)) => Ok(Route::Export {
            provider,
            name: export.into(),
            interface,
            part: 0,
        }),

        Ok(Provider::Program(program, export)) => {
            planned.push(Planned::from_program(program));
            Ok(Route::Export {
                provider: planned.len() - 1,
                name: export.into(),
                interface,
                part: 0,
            })
        }

        Err(why) => {
            let asker = &planned[index].name;
            let why = format!("{asker}.{field}: {why} (interface {interface:#x})");
            Err(refused(why))
        }
    }
}

/// What can serve an interface, and the name of its export that does.
enum Provider<'a> {
    /// A component of the plan, by index.
    Planned(usize, &'a str),
    /// A program not in the plan.
    Program(Program<'a>, &'a str),
}

/// Find the one export of a planned component that serves `interface`, other than
/// the `asker`'s (by index), or if there is none, the one of any program.
fn find_provider<'a>(
    planned: &[Planned<'a>],
    programs: &Programs<'a>,
    interface: u64,
    asker: usize,
) -> Result<Provider<'a>, &'static str> {
    let mut instances = planned
        .iter()
        .enumerate()
        .filter(|&(index, _)| index != asker)
        .flat_map(|(index, p)| {
            let exports = p.program.exports_serving(interface);
            exports.map(move |export| Provider::Planned(index, export))
        });
    if let Some(instance) = instances.next() {
        return match instances.next() {
            None => Ok(instance),
            Some(_) => Err("several exports of the composition serve it"),
        };
    }

    let (program, export) = programs.serving(interface)?;
    Ok(Provider::Program(program, export))
}
