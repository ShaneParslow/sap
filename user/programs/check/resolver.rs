//! The resolver (`interfaces/system/resolver.capnp`) as a service: filling
//! a composition from a request, with the arguments the request gives.

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::methods::resolver;
use sap_interfaces::resolver_capnp::Status;
use sap_interfaces::resolver_capnp::resolver::resolve_params;
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_interfaces::words;
use sap_ring::as_bytes_mut;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::{account, endpoint, println};

use crate::Env;
use crate::processes::{Ended, compose, count, enact, stop, wait};

/// `Resolver.resolve` of a request that asks for nothing, into `compositions`,
/// which needn't be a composition: the reply's label.
pub fn resolve_nothing(info: &Env, compositions: usize) -> usize {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    message
        .init_root::<resolve_params::Builder>()
        .init_request();

    let mut out = [0usize; 16];
    let length = words::pack(&message, &mut out).expect("resolve: the request fits a message");
    let give = [endpoint::Give::copy(compositions)];
    endpoint::call(
        info.resolver,
        resolver::RESOLVE,
        &out[..length],
        &give,
        &mut [],
    )
    .expect("resolve: call")
    .info
    .label()
}

/// `Resolver.resolve` of a request for `counter` as a component with `name`, into the
/// composition `compositions`: the reply's label.
fn resolve_named(info: &Env, compositions: usize, name: &str) -> usize {
    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let request = message
        .init_root::<resolve_params::Builder>()
        .init_request();
    let mut counter = request.init_components(1).get(0);
    counter.set_name(name);
    counter.set_program("counter");

    let mut out = [0usize; MAX_MESSAGE_LENGTH];
    let length = words::pack(&message, &mut out).expect("resolve: the request fits a message");
    let give = [endpoint::Give::copy(compositions)];
    let resolve = resolver::RESOLVE;
    let reply = endpoint::call(info.resolver, resolve, &out[..length], &give, &mut []);
    reply.expect("resolve: call").info.label()
}

/// What a request gives as `probe`'s argument, the service it calls.
#[derive(Clone, Copy)]
enum Service<'a> {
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
/// named "server" if `with_server`: the reply's label.
fn resolve_probe(info: &Env, compositions: usize, service: Service, with_server: bool) -> usize {
    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let request = message
        .init_root::<resolve_params::Builder>()
        .init_request();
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

    let mut out = [0usize; MAX_MESSAGE_LENGTH];
    let length = words::pack(&message, &mut out).expect("resolve: the request fits a message");
    let give = [endpoint::Give::copy(compositions)];
    endpoint::call(
        info.resolver,
        resolver::RESOLVE,
        &out[..length],
        &give,
        &mut [],
    )
    .expect("resolve: call")
    .info
    .label()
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
        let status = resolve_probe(info, compositions, service, false);
        assert_eq!(status, Status::Ok as usize, "an argument passed");
        assert_eq!(enact(compositions), 0, "enact");
        assert_eq!(
            wait(handle),
            Ok(Ended::Exited(answered + 1)),
            "probe called the service passed to it"
        );
    }

    // Another component's export: a fresh service, which answers its first
    // call.
    let (compositions, handle) = compose(info, &[]).expect("compose");
    let status = resolve_probe(info, compositions, Service::ExportOf("server"), true);
    assert_eq!(status, Status::Ok as usize, "an argument from the request");
    assert_eq!(enact(compositions), 0, "enact");
    assert_eq!(
        wait(handle),
        Ok(Ended::Exited(1)),
        "probe called the service in its own composition"
    );
    assert_eq!(used(), before, "the memory comes back");

    // Refusals: left out, though a component of the request serves its
    // interface; a capability nobody passed; and an argument it doesn't have.
    let refusals = [
        (Service::Nothing, true, Status::BadRequest),
        (Service::Passed(0), false, Status::Refused),
        (Service::PassedTwice(0, false), false, Status::BadRequest),
    ];
    for (service, with_server, expected) in refusals {
        let (compositions, handle) = compose(info, &[]).expect("compose");
        let status = resolve_probe(info, compositions, service, with_server);
        assert_eq!(status, expected as usize, "a refused argument");
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
    }

    // One with a name as long as a request may be: with what else describes the
    // component, that wouldn't fit a call on the composition.
    let (compositions, handle) = compose(info, &[]).expect("compose");
    let long = [b'a'; 800];
    let long = core::str::from_utf8(&long).expect("ASCII");
    let status = resolve_named(info, compositions, long);
    assert_eq!(status, Status::BadRequest as usize, "too long a name");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    assert_eq!(used(), before, "refused requests cost nothing");

    println!("a program gets the arguments its request gives, and never one the resolver chose");
}
