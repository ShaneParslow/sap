//! Planning: from the components a request wants to the full list to run,
//! with what each one's imports are bound to.
//!
//! An import a component declares by interface is bound to the export the
//! request names for it, if it does; else to the one planned instance that
//! serves the interface; else to the one program that does, which is planned
//! too, so dependencies pull themselves in. More than one candidate is an
//! error, not a choice.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::component_capnp::import;
use sap_interfaces::resolver_capnp::{catalog_entry, wanted};
use sap_interfaces::supervisor_capnp::OnEnd;

use crate::catalog::{self, export_serving, manifest_of, name_of};
use crate::{Refused, Status, refused, text};

/// A component the resolver will add to the composition.
pub struct Planned<'a> {
    pub name: String,
    pub program: catalog_entry::Reader<'a>,
    /// The settings the request gives it, a message of its bootstrap struct;
    /// empty for none.
    pub settings: &'a [u8],
    pub on_end: OnEnd,
    /// Imports the request binds by hand.
    bindings: Vec<Binding>,
    /// What each of its imports is bound to, in its manifest's order.
    pub routes: Vec<Route>,
}

/// An import bound by hand: `field` of the bootstrap struct is the export
/// `export` of `component`.
struct Binding {
    field: String,
    component: String,
    export: String,
}

/// What an import is bound to.
pub enum Route {
    /// An export of another planned component, `provider` by its index in
    /// the plan.
    Export {
        provider: usize,
        name: String,
        interface: u64,
    },
    /// An export of a component outside the plan, bound by hand.
    External {
        component: String,
        name: String,
        interface: u64,
    },
    /// The component's own export with this name, to serve.
    Serve(String),
    /// What the supervisor holds under this name.
    Held(String),
    /// The Supervisor interface.
    Supervisor,
}

/// Refuse a request because `what` in it can't be read.
fn malformed(what: &str) -> Refused {
    refused(Status::BadRequest, format!("malformed: {what}"))
}

/// Plan the components of `wanted` and everything they need, which comes
/// after them.
pub fn plan<'a>(
    programs: &[catalog_entry::Reader<'a>],
    wanted: capnp::struct_list::Reader<'a, wanted::Owned>,
) -> Result<Vec<Planned<'a>>, Refused> {
    let mut planned = Vec::new();
    for component in wanted.iter() {
        planned.push(Planned::from_request(programs, component)?);
    }

    // Binding a component's imports can plan more components, bound in turn.
    let mut next = 0;
    while next < planned.len() {
        planned[next].routes = bind_imports(&mut planned, programs, next)?;
        next += 1;
    }
    Ok(planned)
}

impl<'a> Planned<'a> {
    /// The component `wanted` describes, its imports not bound yet.
    fn from_request(
        programs: &[catalog_entry::Reader<'a>],
        wanted: wanted::Reader<'a>,
    ) -> Result<Self, Refused> {
        let mut bindings = Vec::new();
        for binding in wanted.get_routes().map_err(|_| malformed("routes"))? {
            let read = |field| {
                text(field)
                    .map(String::from)
                    .ok_or_else(|| malformed("a route"))
            };
            bindings.push(Binding {
                field: read(binding.get_field())?,
                component: read(binding.get_component())?,
                export: read(binding.get_export())?,
            });
        }

        let name = text(wanted.get_name()).ok_or_else(|| malformed("a name"))?;
        let program = text(wanted.get_program()).ok_or_else(|| malformed("a program"))?;
        Ok(Planned {
            name: name.into(),
            program: catalog::find(programs, program)?,
            settings: wanted.get_settings().unwrap_or(&[]),
            on_end: wanted.get_on_end().unwrap_or(OnEnd::Forget),
            bindings,
            routes: Vec::new(),
        })
    }

    /// `program`, needed by a component of the plan: named after itself,
    /// with no settings, and restarted when it fails, as services are.
    fn from_program(program: catalog_entry::Reader<'a>) -> Self {
        Planned {
            name: name_of(program).into(),
            program,
            settings: &[],
            on_end: OnEnd::Restart,
            bindings: Vec::new(),
            routes: Vec::new(),
        }
    }

    /// Check that every binding names an import the program declares by
    /// interface: the only kind that can be bound by hand.
    fn check_bindings(
        &self,
        imports: capnp::struct_list::Reader<'a, import::Owned>,
    ) -> Result<(), Refused> {
        for Binding { field, .. } in &self.bindings {
            let declared = imports.iter().any(|import| {
                let by_interface = matches!(import.which(), Ok(import::Interface(_)));
                text(import.get_field()) == Some(field) && by_interface
            });
            if !declared {
                let why = format!("{}: no import {field} to bind", self.name);
                return Err(refused(Status::BadRequest, why));
            }
        }
        Ok(())
    }
}

/// What each import of `planned[index]` is bound to, in its manifest's
/// order. Components planned to serve them are added to `planned`.
fn bind_imports<'a>(
    planned: &mut Vec<Planned<'a>>,
    programs: &[catalog_entry::Reader<'a>],
    index: usize,
) -> Result<Vec<Route>, Refused> {
    let imports = manifest_of(planned[index].program)
        .get_imports()
        .map_err(|_| malformed("a manifest"))?;
    planned[index].check_bindings(imports)?;

    let mut routes = Vec::new();
    for import in imports {
        let field = text(import.get_field()).unwrap_or("?");
        let route = match import.which().map_err(|_| malformed("an import"))? {
            import::Interface(interface) => {
                bind_interface(planned, programs, index, field, interface)?
            }

            import::Serves(export) => {
                let export = text(export).ok_or_else(|| malformed("an export"))?;
                Route::Serve(export.into())
            }

            import::Held(held) => match text(held).ok_or_else(|| malformed("a held name"))? {
                "supervisor" => Route::Supervisor,
                held => Route::Held(held.into()),
            },
        };
        routes.push(route);
    }
    Ok(routes)
}

/// Bind the import `field` of `planned[index]`, declared by `interface`: to
/// the export the request names, or to whatever serves the interface, which
/// is added to `planned` if it isn't there.
fn bind_interface<'a>(
    planned: &mut Vec<Planned<'a>>,
    programs: &[catalog_entry::Reader<'a>],
    index: usize,
    field: &str,
    interface: u64,
) -> Result<Route, Refused> {
    let by_hand = planned[index].bindings.iter().find(|b| b.field == field);
    if let Some(Binding {
        component, export, ..
    }) = by_hand
    {
        let name = export.clone();
        let provider = planned.iter().position(|p| p.name == *component);
        return Ok(match provider {
            Some(provider) => Route::Export {
                provider,
                name,
                interface,
            },
            None => Route::External {
                component: component.clone(),
                name,
                interface,
            },
        });
    }

    match find_provider(planned, programs, interface, index) {
        Ok(Provider::Planned(provider, export)) => Ok(Route::Export {
            provider,
            name: export.into(),
            interface,
        }),

        Ok(Provider::Program(program, export)) => {
            planned.push(Planned::from_program(program));
            Ok(Route::Export {
                provider: planned.len() - 1,
                name: export.into(),
                interface,
            })
        }

        Err(why) => {
            let asker = &planned[index].name;
            let why = format!("{asker}.{field}: {why} (interface {interface:#x})");
            Err(refused(Status::Unresolved, why))
        }
    }
}

/// What can serve an interface, and the name of its export that does.
enum Provider<'a> {
    /// A component of the plan, by index.
    Planned(usize, &'a str),
    /// A program not in the plan.
    Program(catalog_entry::Reader<'a>, &'a str),
}

/// Find the one planned component that exports `interface`, other than the
/// `asker` (by index), or if there is none, the one program that does.
fn find_provider<'a>(
    planned: &[Planned<'a>],
    programs: &[catalog_entry::Reader<'a>],
    interface: u64,
    asker: usize,
) -> Result<Provider<'a>, &'static str> {
    let mut instances = planned
        .iter()
        .enumerate()
        .filter(|&(index, _)| index != asker)
        .filter_map(|(index, p)| {
            let export = export_serving(p.program, interface)?;
            Some(Provider::Planned(index, export))
        });
    if let Some(instance) = instances.next() {
        return match instances.next() {
            None => Ok(instance),
            Some(_) => Err("several instances serve it"),
        };
    }

    let mut candidates = programs.iter().filter_map(|&program| {
        let export = export_serving(program, interface)?;
        Some(Provider::Program(program, export))
    });
    match (candidates.next(), candidates.next()) {
        (Some(program), None) => Ok(program),
        (None, _) => Err("nothing serves it"),
        (Some(_), Some(_)) => Err("several programs serve it"),
    }
}
