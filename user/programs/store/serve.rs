//! The store's interfaces (`interfaces/system/store.capnp`), served from the
//! graph: which object a call is on is in the badge of the capability it came
//! through (`object`).

use alloc::vec::Vec;

use sap_interfaces::rpc::{ref_, storage_account, storage_control};
use sap_interfaces::store_capnp::{
    ref_ as ref_methods, storage_account as account_methods, storage_control as control_methods,
};
use sap_process::parent;
use sap_rpc::{Answer, Answered, Exception, Give, Gives, Kind, MAX_CAPABILITIES, Request};
use sap_rt::abi::rights;
use sap_rt::slots::{self, slot};

use crate::graph::{Error, Graph};
use crate::memory::Memory;
use crate::object::Object;
use crate::value::{self, Link, MAX_WORDS, Value};

/// What capabilities to objects may do: call, with and for capabilities.
const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

/// Answer `request`, a call on the store or one of its objects.
pub fn serve(service: &mut Service, request: &Request, answer: Answer) -> Answered {
    service.outgoing.used = 0;
    service.memory.keep_reserve();
    // The clients of the export have badges of the supervisor's.
    let object = match request.badge {
        parent::ROUTE_BADGES.. => Some(Object::Account(service.graph.top())),
        badge => Object::from_badge(badge),
    };
    match object {
        Some(object @ (Object::Ref(number) | Object::ReadOnlyRef(number))) => {
            let mut server = RefServer {
                service,
                number,
                is_writable: matches!(object, Object::Ref(_)),
            };
            ref_::serve(&mut server, request, answer)
        }
        Some(Object::Account(number)) => {
            storage_account::serve(&mut AccountServer { service, number }, request, answer)
        }
        Some(Object::Control(number)) => {
            storage_control::serve(&mut ControlServer { service, number }, request, answer)
        }
        None => answer.exception(&Exception::failed("not an object of the store's")),
    }
}

pub struct Service {
    graph: Graph,
    memory: Memory,
    outgoing: Outgoing,
}

impl Service {
    /// With a new graph, whose accounts may use `limit` bytes together, for the
    /// capabilities to the endpoint in slot `endpoint`.
    pub fn new(endpoint: usize, limit: u64) -> Self {
        let first = slots::alloc_range(MAX_CAPABILITIES).expect("store: slots");
        Service {
            graph: Graph::new(limit),
            memory: Memory::new(),
            outgoing: Outgoing {
                endpoint,
                first,
                used: 0,
            },
        }
    }
}

/// Makes the capabilities that an answer gives.
struct Outgoing {
    endpoint: usize,
    /// The first of `MAX_CAPABILITIES` slots for them, and how many of those
    /// the answer being written uses.
    first: usize,
    used: usize,
}

impl Outgoing {
    /// A new capability to `object`, to go with the answer.
    fn give(&mut self, object: Object) -> Result<Give, Exception> {
        assert!(self.used < MAX_CAPABILITIES);
        let made = self.first + self.used;
        self.used += 1;

        // There may be one from an answer that ended as an exception.
        let minted = slot(made).delete().and_then(|()| {
            let endpoint = slot(self.endpoint);
            slot(made).mint_from(endpoint, CLIENT_RIGHTS, object.badge())
        });
        match minted {
            Ok(()) => Ok(Give::moved(made)),
            Err(_) => Err(Exception::failed("making a capability")),
        }
    }
}

impl From<Error> for Exception {
    fn from(error: Error) -> Self {
        match error {
            Error::Gone => Exception::failed("it is gone from the store"),
            Error::OverLimit => {
                Exception::new(Kind::Overloaded, "over the limit of a storage account")
            }
            Error::OutOfMemory => Exception::new(Kind::Overloaded, "the store is out of memory"),
            Error::LimitTooHigh => Exception::failed("a limit above the account's own"),
            Error::TooDeep => Exception::failed("too many accounts under each other"),
        }
    }
}

/// A ref, for one call.
struct RefServer<'a> {
    service: &'a mut Service,
    number: u64,
    is_writable: bool,
}

impl ref_::Server for RefServer<'_> {
    fn read(
        &mut self,
        _: &Request,
        _: ref_methods::read_params::Reader,
        mut results: ref_methods::read_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let Service {
            graph, outgoing, ..
        } = &mut *self.service;
        let Some(value) = graph.read(self.number)? else {
            return Ok(());
        };

        // Those whose objects are gone are left out.
        let mut capabilities = [None; MAX_CAPABILITIES];
        for (link, place) in value.links.iter().zip(&mut capabilities) {
            if graph.has(link.to) {
                *place = Some((link.word, outgoing.give(link.to)?));
            }
        }

        results.set_hash(&value.hash);
        results.set_type(value.type_id);
        results.set_value_opaque(gives, &value.words, capabilities.into_iter().flatten());
        Ok(())
    }

    fn write(
        &mut self,
        request: &Request,
        params: ref_methods::write_params::Reader,
        mut results: ref_methods::write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        if !self.is_writable {
            return Err(Exception::failed("a ref that is only for reading"));
        }

        let Service {
            graph,
            memory,
            outgoing,
        } = &mut *self.service;
        let old = graph.read(self.number)?;
        let current = old.map_or(&[][..], |value| &value.hash);
        if params.get_expected()? != current {
            results.set_hash(current);
            return Ok(());
        }

        // One that makes room for others has to work when there is no memory.
        let is_growth_possible = memory.check();
        memory.use_reserve()?;
        let value = received_value(outgoing.endpoint, request, params)?;
        if value.cost() > old.map_or(0, Value::cost) {
            is_growth_possible?;
        }
        let hash = value.hash;
        graph.write(self.number, value)?;
        results.set_written(true);
        results.set_hash(&hash);
        Ok(())
    }

    fn read_only(
        &mut self,
        _: &Request,
        _: ref_methods::read_only_params::Reader,
        mut results: ref_methods::read_only_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let Service {
            graph, outgoing, ..
        } = &mut *self.service;
        let object = Object::ReadOnlyRef(self.number);
        if !graph.has(object) {
            return Err(Error::Gone.into());
        }
        results.give_ref(gives, outgoing.give(object)?);
        Ok(())
    }
}

/// The value in the params of `write`. Its capabilities have to be the store's
/// own, to `endpoint`.
fn received_value(
    endpoint: usize,
    request: &Request,
    params: ref_methods::write_params::Reader,
) -> Result<Value, Exception> {
    let mut words = [0; MAX_WORDS];
    let mut links = Vec::new();
    let len = params.value_opaque(request, &mut words, |arrived, word| {
        let arrived = arrived.ok_or_else(|| Exception::failed("a capability didn't arrive"))?;
        // One that arrived may be in the value more than once.
        if links.len() == MAX_CAPABILITIES {
            return Err(Exception::failed("too many capabilities in a value"));
        }
        let to = saved_object(endpoint, arrived)?;
        links.push(Link { word, to });
        Ok(())
    })?;
    if !value::fits(len, links.len()) {
        return Err(Exception::failed("too long a value"));
    }
    Ok(Value::new(params.get_type(), &words[..len], &links))
}

/// What the capability in slot `arrived` is to, if it is one the store made to
/// an object.
fn saved_object(endpoint: usize, arrived: usize) -> Result<Object, Exception> {
    let badge = slot(arrived).badge_on(endpoint).ok().flatten();
    badge
        .and_then(Object::from_badge)
        .ok_or_else(|| Exception::failed("a capability that isn't to an object of the store's"))
}

/// A storage account, for one call.
struct AccountServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl storage_account::Server for AccountServer<'_> {
    fn root(
        &mut self,
        _: &Request,
        _: account_methods::root_params::Reader,
        mut results: account_methods::root_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let root = self.service.graph.root(self.number)?;
        results.give_ref(gives, self.service.outgoing.give(Object::Ref(root))?);
        Ok(())
    }

    fn create(
        &mut self,
        _: &Request,
        _: account_methods::create_params::Reader,
        mut results: account_methods::create_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        self.service.memory.check()?;
        let created = self.service.graph.create(self.number)?;
        results.give_ref(gives, self.service.outgoing.give(Object::Ref(created))?);
        Ok(())
    }

    fn usage(
        &mut self,
        _: &Request,
        _: account_methods::usage_params::Reader,
        mut results: account_methods::usage_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let (used, limit) = self.service.graph.usage(self.number)?;
        results.set_used(used);
        results.set_limit(limit);
        Ok(())
    }

    fn child(
        &mut self,
        _: &Request,
        params: account_methods::child_params::Reader,
        mut results: account_methods::child_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let Service {
            graph,
            memory,
            outgoing,
        } = &mut *self.service;
        memory.check()?;
        let child = graph.child(self.number, params.get_limit())?;
        results.give_account(gives, outgoing.give(Object::Account(child))?);
        results.give_control(gives, outgoing.give(Object::Control(child))?);
        Ok(())
    }

    fn collect(
        &mut self,
        _: &Request,
        _: account_methods::collect_params::Reader,
        _: account_methods::collect_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Ok(self.service.graph.collect(self.number)?)
    }
}

/// An account's control, for one call.
struct ControlServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl storage_control::Server for ControlServer<'_> {
    fn end(
        &mut self,
        _: &Request,
        _: control_methods::end_params::Reader,
        _: control_methods::end_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Ok(self.service.graph.end(self.number)?)
    }
}
