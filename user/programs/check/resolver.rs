//! The resolver (`interfaces/system/resolver.capnp`) as a service: filling
//! a composition from a request, with the arguments the request gives.

use sap_interfaces::resolver_capnp::request;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::rpc::resolver;
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_rpc::{Exception, Give, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::{account, println};

use crate::Env;
use crate::channels::with_channel;
use crate::processes::{Ended, compose, count, enact, refused, stop, wait};

/// `Resolver.resolve` of the request that `describe` writes, into `compositions`, which
/// needn't be a composition.
fn resolve(
    info: &Env,
    compositions: usize,
    describe: impl FnOnce(request::Builder),
) -> Result<(), Exception> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut resolver = resolver::Client(Object::new(info.resolver));
    let resolved = resolver.resolve(&mut words, |mut params, gives| {
        params.give_compositions(gives, Give::copy(compositions));
        describe(params.init_request());
    });
    refused(resolved.map(drop))
}

/// The same with all params but the composition from `describe`, and on a channel, as they
/// may be longer than a call through the kernel.
pub fn resolve_with(
    info: &Env,
    compositions: usize,
    describe: impl FnOnce(resolve_params::Builder),
) -> Result<(), Exception> {
    with_channel(
        info.resolver,
        Window::NONE,
        |connection, on_resolver, words| {
            let mut resolver = resolver::Client(connection.object(on_resolver));
            let resolved = resolver.resolve(words, |mut params, gives| {
                params.give_compositions(gives, Give::copy(compositions));
                describe(params);
            });
            refused(resolved.map(drop))
        },
    )
}

/// `Resolver.resolve` of a request that asks for nothing.
pub fn resolve_nothing(info: &Env, compositions: usize) -> Result<(), Exception> {
    resolve(info, compositions, |_| ())
}

/// `Resolver.resolve` of a request for `counter` as a component with `name`.
fn resolve_named(info: &Env, compositions: usize, name: &str) -> Result<(), Exception> {
    resolve(info, compositions, |request| {
        let mut counter = request.init_components(1).get(0);
        counter.set_name(name);
        counter.set_program("counter");
    })
}

/// What a request gives as `probe`'s argument, the service it calls.
#[derive(Clone, Copy)]
pub enum Service<'a> {
    Nothing,
    /// The capability passed to the composition with this index.
    Passed(u32),
    /// The same, and it again for an import that `probe` doesn't have: with `true`,
    /// only if it is declared.
    PassedTwice(u32, bool),
    /// The export `service` of this component.
    ExportOf(&'a str),
}

/// `Resolver.resolve` into the composition `compositions`, of a request for
/// `probe` with `service`, whose end ends the composition, and for a `peer`
/// named "server" if `with_server`.
fn resolve_probe(
    info: &Env,
    compositions: usize,
    service: Service,
    with_server: bool,
) -> Result<(), Exception> {
    resolve(info, compositions, |request| {
        describe_probe(request, service, with_server);
    })
}

/// Write the request of `resolve_probe` into `request`.
pub fn describe_probe(request: request::Builder, service: Service, with_server: bool) {
    let mut components = request.init_components(1 + u32::from(with_server));

    let mut probe = components.reborrow().get(0);
    probe.set_name("probe");
    probe.set_program("probe");
    probe.set_on_end(OnEnd::EndComposition);
    if !matches!(service, Service::Nothing) {
        let is_twice = matches!(service, Service::PassedTwice(..));
        let mut routes = probe.init_routes(1 + u32::from(is_twice));
        let mut route = routes.reborrow().get(0);
        route.set_field("service");
        match service {
            Service::Nothing => {}
            Service::Passed(index) => route.set_passed(index),
            Service::PassedTwice(index, if_declared) => {
                route.set_passed(index);
                let mut second = routes.get(1);
                second.set_field("nothing");
                second.set_passed(index);
                second.set_if_declared(if_declared);
            }
            Service::ExportOf(component) => {
                let mut export = route.init_export();
                export.set_component(component);
                export.set_name("service");
            }
        }
    }

    if with_server {
        let mut server = components.get(1);
        server.set_name("server");
        server.set_program("peer");
    }
}

/// Arguments: `probe` is started with the service its request gives, a
/// capability passed by check or an export of another component, and exits
/// with that service's count. The resolver never chooses one itself.
pub fn check_arguments(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();

    // The service check passes: it has answered one call more than check
    // made, and probe exits with that count.
    for service in [Service::Passed(0), Service::PassedTwice(0, true)] {
        let answered = count(info.restartable).expect("count");
        let (compositions, handle) = compose(info, &[info.restartable]).expect("compose");
        let resolved = resolve_probe(info, compositions, service, false);
        assert_eq!(resolved, Ok(()), "an argument passed");
        assert_eq!(enact(compositions), Ok(()), "enact");
        assert_eq!(
            wait(handle),
            Ok(Ended::Exited(answered + 1)),
            "probe called the service passed to it"
        );
    }

    // Another component's export: a fresh service, which answers its first
    // call.
    let (compositions, handle) = compose(info, &[]).expect("compose");
    let resolved = resolve_probe(info, compositions, Service::ExportOf("server"), true);
    assert_eq!(resolved, Ok(()), "an argument from the request");
    assert_eq!(enact(compositions), Ok(()), "enact");
    assert_eq!(
        wait(handle),
        Ok(Ended::Exited(1)),
        "probe called the service in its own composition"
    );
    assert_eq!(used(), before, "the memory comes back");

    // Refusals: left out, though a component of the request serves its
    // interface; a capability nobody passed; and an argument it doesn't have.
    let refusals = [
        (
            Service::Nothing,
            true,
            "probe.service: an argument the request doesn't give",
        ),
        (
            Service::Passed(0),
            false,
            "adding probe: malformed, or more than it may have",
        ),
        (
            Service::PassedTwice(0, false),
            false,
            "probe: no import nothing to bind",
        ),
    ];
    for (service, with_server, why) in refusals {
        let (compositions, handle) = compose(info, &[]).expect("compose");
        let resolved = resolve_probe(info, compositions, service, with_server);
        assert_eq!(resolved, Err(Exception::failed(why)));
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
    }

    // A name longer than a server could hear of its client.
    let (compositions, handle) = compose(info, &[]).expect("compose");
    let long = [b'a'; 400];
    let long = core::str::from_utf8(&long).expect("ASCII");
    let named = resolve_named(info, compositions, long);
    assert_eq!(named, Err(Exception::failed("too long: a name")));
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    assert_eq!(used(), before, "refused requests cost nothing");

    println!("a program gets the arguments its request gives, and never one the resolver chose");
}
