//! Processes: a second program in its own address space, built by hand;
//! the Supervisor interface; the supervisor's exports as the log shows them; and
//! restart.

use crate::channels::with_channel;
use crate::components::counter_capnp::counter_bootstrap;
use crate::components::peer_capnp::peer_bootstrap;
use crate::{Env, expect, slot, untyped_at_least};
use alloc::vec;
use alloc::vec::Vec;
use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use sap_interfaces::component_capnp::{DRIVER_PRIORITY, PROGRAM_PRIORITY};
use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::log_capnp::log::{write_params, write_results};
use sap_interfaces::methods::restartable;
use sap_interfaces::native_capnp::{self, native};
use sap_interfaces::restartable_capnp::restartable::count_results;
use sap_interfaces::rpc::{compositions, instance, log, supervisor};
use sap_interfaces::supervisor_capnp::{OnEnd, component, end, route};
use sap_interfaces::words;
use sap_loader::{self as loader, Give, LAUNCH, Launch, LoadError, Parent, Slots};
use sap_process::{parent, process_slot};
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rpc::{CALL_WORDS, CAPABILITY_WORDS, Caller, Exception, Kind, Method, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::{error, fault, object, rights};
use sap_rt::addresses::Addresses;
use sap_rt::sys::Error;
use sap_rt::{account, endpoint, mapping, println, slots, startup, sys, tcb, untyped, vspace};

/// The second program, built by this crate's build script.
pub static PEER: &[u8] = include_bytes!(env!("PEER_ELF"));

/// What a peer does: `PeerBootstrap.mode`.
#[derive(Clone, Copy)]
pub enum Mode {
    Call,
    EchoWords,
    ServeEcho,
    Misbehave,
    SumBytes,
    Exit(u32),
    Crash,
    Restartable,
    EchoMessages,
    Exchange,
    AnswerThenCrash,
    AnswerCalls,
    ServeCalls,
    ServeOpened,
    OpenAndCrash,
    KeepChannels,
    OpenAndExit,
    OpenAndStay,
    TellExports,
    CallWhenAsked,
    CrashWhenAsked,
    ServeGate,
    RelayGate,
}

/// A peer's bootstrap message and its length, built in a buffer of its
/// own: `mode`, then the indices of its imports in the order `connect_peer`
/// and `check_process` give them.
pub fn peer_bootstrap(mode: Mode, data_pages: usize) -> ([u8; 256], usize) {
    let mut scratch = [0u64; 32];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<peer_bootstrap::Builder>();
    bootstrap.set_endpoint(0);
    let mut m = bootstrap.reborrow().init_mode();
    match mode {
        Mode::Call => m.set_call(()),
        Mode::EchoWords => m.set_echo_words(()),
        Mode::ServeEcho => m.set_serve_echo(()),
        Mode::Misbehave => m.set_misbehave(()),
        Mode::SumBytes => m.set_sum_bytes(()),
        Mode::Exit(code) => m.set_exit(code),
        Mode::Crash => m.set_crash(()),
        Mode::Restartable => m.set_restartable(()),
        Mode::EchoMessages => m.set_echo_messages(()),
        Mode::Exchange => m.set_exchange(()),
        Mode::AnswerThenCrash => m.set_answer_then_crash(()),
        Mode::AnswerCalls => m.set_answer_calls(()),
        Mode::ServeCalls => m.set_serve_calls(()),
        Mode::ServeOpened => m.set_serve_opened(()),
        Mode::OpenAndCrash => m.set_open_and_crash(()),
        Mode::KeepChannels => m.set_keep_channels(()),
        Mode::OpenAndExit => m.set_open_and_exit(()),
        Mode::OpenAndStay => m.set_open_and_stay(()),
        Mode::TellExports => m.set_tell_exports(()),
        Mode::CallWhenAsked => m.set_call_when_asked(()),
        Mode::CrashWhenAsked => m.set_crash_when_asked(()),
        Mode::ServeGate => m.set_serve_gate(()),
        Mode::RelayGate => m.set_relay_gate(()),
    }
    let mut channel = bootstrap.init_channel();
    channel.set_data_pages(data_pages as u32);
    channel.set_notification(1);
    channel.set_doorbell(2);
    channel.set_reply(3);
    channel.set_take_from(4);
    channel.set_put_into(5);
    let segments = message.get_segments_for_output();
    assert_eq!(segments.len(), 1, "a bootstrap message is one segment");
    // Copied out: the allocator zeroes its buffer when the message goes.
    let mut bytes = [0; 256];
    bytes[..segments[0].len()].copy_from_slice(segments[0]);
    (bytes, segments[0].len())
}

/// Load the peer into a process of its own and talk to it: a call across
/// address spaces, and its attempt to read this process's memory, which
/// faults and is reported here.
pub fn check_process(info: &Env) {
    let base = info.empty.start + 300;
    let parent_untyped = untyped_at_least(info, 21);
    let (ep, reply, badged) = (base, base + 1, base + 2);
    expect(
        "retype endpoint",
        untyped::retype(parent_untyped, object::ENDPOINT, 0, slot(ep), 1),
        Ok(()),
    );
    expect(
        "retype reply",
        untyped::retype(parent_untyped, object::REPLY, 0, slot(reply), 1),
        Ok(()),
    );
    expect(
        "badge",
        slot(badged).mint_from(slot(ep), rights::WRITE | rights::GRANT, 0x9ee),
        Ok(()),
    );

    // Where this process fills pages; the peer will try to read it.
    let scratch_page = Addresses::new(1).expect("an address");
    let scratch = scratch_page.start();
    let parent = Parent {
        cnode: process_slot::CNODE,
        vspace: process_slot::VSPACE,
        asid_pool: info.asid_pool,
        authority: process_slot::TCB,
        untyped: parent_untyped,
        scratch,
        user_end: info.user_end,
        timer_hz: info.timer_hz,
        cpus: info.cpus,
        flags: info.flags,
    };
    let mut slots = Slots {
        next: base + 3,
        end: base + 600,
    };
    let (bootstrap, len) = peer_bootstrap(Mode::Call, 0);
    let imports = [(slot(badged), Give::Copy(rights::WRITE | rights::GRANT))];
    let launch = Launch {
        priority: startup::priority(),
        spare_bits: Some(16),
        imports: &imports,
        bootstrap: &bootstrap[..len],
        ..LAUNCH
    };

    // Refused loads: errors, not panics, since the loader loads on others' behalf.
    let refused = |result: Result<loader::Process, LoadError>| result.err();
    assert_eq!(
        refused(loader::load(&[0x7f; 64], &parent, &mut slots, &launch)),
        Some(LoadError::BadImage("not an ELF file"))
    );
    let too_many = [(slot(badged), Give::Copy(rights::READ)); 64];
    let crowded = Launch {
        imports: &too_many,
        ..LAUNCH
    };
    assert_eq!(
        refused(loader::load(PEER, &parent, &mut slots, &crowded)),
        Some(LoadError::BadLaunch("too many imports"))
    );
    let small = slots.next;
    slots.next += 1;
    expect(
        "small untyped",
        untyped::retype(parent_untyped, object::UNTYPED, 14, slot(small), 1),
        Ok(()),
    );
    let starved = Parent {
        untyped: small,
        ..parent
    };
    let result = refused(loader::load(PEER, &starved, &mut slots, &launch));
    assert_eq!(
        result,
        Some(LoadError::Sys(Error(error::NOT_ENOUGH_MEMORY))),
        "a load from 16 KiB of untyped memory"
    );
    expect("clean up the partial process", slot(small).revoke(), Ok(()));

    let peer = loader::load(PEER, &parent, &mut slots, &launch).expect("load the peer");
    // The process ABI's slots: its own objects, its spare untyped, its import.
    let theirs = |index| {
        peer.slot(index)
            .identify()
            .map(|id| id.object_type)
            .map_err(|e| e.0)
    };
    for (index, wanted) in [
        (process_slot::TCB, object::TCB),
        (process_slot::CNODE, object::CNODE),
        (process_slot::VSPACE, object::PAGE_TABLE),
        (process_slot::UNTYPED, object::UNTYPED),
        (process_slot::FIRST_IMPORT, object::ENDPOINT),
    ] {
        assert_eq!(theirs(index), Ok(wanted), "the peer's slot {index}");
    }
    assert_eq!(
        theirs(process_slot::FIRST_IMPORT + 1),
        Err(error::FAILED_LOOKUP),
        "the peer has one import"
    );
    expect(
        "fault handler",
        tcb::set_fault_handler(peer.tcb, Some(badged)),
        Ok(()),
    );
    // Something mapped at the scratch address, so the peer's read would
    // succeed if it could see this address space.
    expect(
        "scratch page",
        untyped::retype(parent_untyped, object::FRAME_4K, 0, slot(slots.next), 1),
        Ok(()),
    );
    let marker = slots.next;
    slots.next += 1;
    let mapped = mapping::map(marker, scratch, rights::READ | rights::WRITE);
    expect("map scratch", mapped, Ok(()));
    let free = peer.addresses.start..peer.addresses.end;
    assert!(free.contains(&scratch), "nothing is there in the peer");
    peer.start().expect("start the peer");

    let mut words = [0; 8];
    let first = endpoint::recv(ep, reply, &mut words).expect("receive the peer's call");
    assert_eq!(
        (first.badge, first.info.label(), first.info.length()),
        (0x9ee, 1, 6),
        "the peer's call"
    );
    assert_eq!(words[..6], [1, 2, 3, 4, 5, 6], "the peer's words");
    let doubled = [2, 4, 6, 8, 10, 12];
    let second = endpoint::reply_recv(ep, reply, 0, &doubled, &[], &mut words)
        .expect("receive the peer's report");
    assert_eq!(
        (second.info.label(), words[0]),
        (2, 42),
        "the peer should report the sum of the reply"
    );
    let told = [scratch as u64];
    let fault_msg = endpoint::reply_recv(ep, reply, 0, &told, &[], &mut words)
        .expect("receive the peer's fault");
    assert_eq!(
        (fault_msg.info.label(), words[fault::ADDRESS]),
        (fault::VM, scratch as u64),
        "the peer's read should fault"
    );
    expect(
        "leave it suspended",
        endpoint::reply(reply, 1, &[], &[]),
        Ok(()),
    );

    expect("unmap scratch", vspace::unmap_frame(marker), Ok(()));

    // A bootstrap message longer than a page: the struct three pages in,
    // past zeroed words its root pointer skips. The peer exits with the
    // code it reads there.
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(9), 0);
    let mut message: Vec<u64> = bootstrap[..len]
        .chunks(8)
        .map(|c| {
            let mut word = [0u8; 8];
            word[..c.len()].copy_from_slice(c);
            u64::from_le_bytes(word)
        })
        .collect();
    const SKIP: usize = 3 * 512;
    // A struct pointer's offset, in words, is its bits 2 to 31; the
    // struct has no pointers of its own to adjust.
    message[0] += (SKIP as u64) << 2;
    message.splice(1..1, core::iter::repeat_n(0, SKIP));
    let far: Vec<u8> = message.iter().flat_map(|w| w.to_le_bytes()).collect();
    let long = Launch {
        priority: startup::priority(),
        parent_endpoint: Some(badged),
        bootstrap: &far,
        ..LAUNCH
    };
    loader::load(PEER, &parent, &mut slots, &long)
        .and_then(|p| Ok(p.start()?))
        .expect("load with a long bootstrap");
    let exit = endpoint::recv(ep, reply, &mut words).expect("the peer's exit");
    assert_eq!(
        (exit.info.label(), words[0]),
        (parent::EXIT, 9),
        "the peer read its bootstrap past its first page"
    );
    // A stack that would reach the heap; a bootstrap message would too.
    let refused_large = refused(loader::load(
        PEER,
        &parent,
        &mut slots,
        &Launch {
            stack_pages: 1 << 26,
            ..long
        },
    ));
    assert_eq!(
        refused_large,
        Some(LoadError::BadLaunch(
            "too large an image, a stack or a bootstrap message"
        ))
    );
    expect("revoke", slot(parent_untyped).revoke(), Ok(()));
    drop(scratch_page);
    println!(
        "a second process, calls between address spaces, isolation and a bootstrap of several \
         pages behave"
    );
}

/// A route of a component started through the Supervisor interface.
#[derive(Clone, Copy)]
pub enum To<'a> {
    Passed(u32),
    Client(&'a str, &'a str),
    /// The same, for a part of the export.
    Part(&'a str, &'a str, u16),
    Serve,
    Held(&'a str),
    Supervisor,
}

/// A component to start through the Supervisor interface: `program` in an account of
/// 2 MiB, unless it says otherwise, built from 1 MiB of it.
#[derive(Clone, Copy)]
pub struct Component<'a> {
    pub name: &'a str,
    pub image_hash: &'a [u8],
    pub bootstrap: &'a [u8],
    pub routes: &'a [To<'a>],
    /// Where its image comes from, if the loader doesn't have it.
    pub image: Option<To<'a>>,
    pub exports: &'a [&'a str],
    /// Whether its clients may open channels to it.
    pub takes_channels: bool,
    /// Whether it ends by itself when it is asked to.
    pub finishes: bool,
    pub on_end: OnEnd,
    pub reservation: u64,
    pub limit: u64,
    /// What the program's own schema declares: only the resolver reads that.
    pub format: u64,
    /// This many bytes for its loader, instead of what a native program has, if any.
    pub parameters: u32,
    pub stack_pages: u16,
    /// Its priority, and the highest that it may give its threads and what it starts.
    pub priority: u8,
    pub max_priority: u8,
}

impl<'a> Component<'a> {
    pub fn new(name: &'a str, image_hash: &'a [u8], bootstrap: &'a [u8]) -> Self {
        Self {
            name,
            image_hash,
            bootstrap,
            routes: &[],
            image: None,
            exports: &[],
            takes_channels: false,
            finishes: false,
            on_end: OnEnd::Forget,
            reservation: 2 << 20,
            limit: 2 << 20,
            format: native_capnp::FORMAT,
            parameters: 0,
            stack_pages: 4,
            priority: PROGRAM_PRIORITY,
            max_priority: 0,
        }
    }
}

/// Write `component` into `c`.
pub fn fill(mut c: component::Builder, component: &Component) {
    c.set_name(component.name);
    c.set_image_hash(component.image_hash);
    c.set_bootstrap(component.bootstrap);
    c.set_on_end(component.on_end);
    c.set_takes_channels(component.takes_channels);
    let mut exports = c.reborrow().init_exports(component.exports.len() as u32);
    for (i, name) in component.exports.iter().enumerate() {
        exports.reborrow().get(i as u32).set_name(name);
    }
    let mut limits = c.reborrow().init_limits();
    let mut terms = limits.reborrow().init_memory();
    terms.set_reservation(component.reservation);
    terms.set_limit(component.limit.max(component.reservation));
    limits.set_priority(component.priority);
    limits.set_max_priority(component.max_priority);
    c.set_format(component.format);
    c.set_finishes(component.finishes);
    let parameters = c.reborrow().init_parameters();
    if component.parameters > 0 {
        parameters.initn_as::<capnp::data::Builder>(component.parameters);
    } else {
        let mut native: native::Builder = parameters.init_as();
        native.set_stack_pages(component.stack_pages);
    }
    if let Some(to) = component.image {
        fill_route(c.reborrow().init_image(), to);
    }
    let mut routes = c.init_imports(component.routes.len() as u32);
    for (i, &to) in component.routes.iter().enumerate() {
        fill_route(routes.reborrow().get(i as u32), to);
    }
}

fn fill_route(mut route: route::Builder, to: To) {
    match to {
        To::Passed(n) => route.set_passed(n),
        To::Client(c, n) => {
            let mut client = route.init_client();
            client.set_component(c);
            client.set_name(n);
        }
        To::Part(c, n, part) => {
            let mut client = route.init_client();
            client.set_component(c);
            client.set_name(n);
            client.set_part(part);
        }
        To::Serve => route.set_serve(()),
        To::Held(n) => route.init_held().set_name(n),
        To::Supervisor => route.set_supervisor(()),
    }
}

/// The description of `component`, as a message.
pub fn describe(component: &Component) -> Vec<u64> {
    let data = component.bootstrap.len() + component.parameters as usize;
    let mut scratch = vec![0; 128 + data / 8];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    fill(message.init_root(), component);

    let segments = message.get_segments_for_output();
    let (words, _) = segments[0].as_chunks();
    words.iter().map(|&word| u64::from_le_bytes(word)).collect()
}

/// Have `read` read the component that `description` has.
fn described<R>(description: &[u64], read: impl FnOnce(component::Reader) -> R) -> R {
    let segments = [as_bytes(description)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    read(reader.get_root().expect("a component"))
}

/// Memory for the messages of one call through the kernel.
const WORDS: [u64; MAX_MESSAGE_LENGTH] = [0; MAX_MESSAGE_LENGTH];

/// Why the supervisor or the resolver refused, if that is why there is no result.
pub fn refused<T>(result: Result<T, sap_rpc::Error>) -> Result<T, Exception> {
    result.map_err(|error| match error {
        sap_rpc::Error::Exception(exception) => exception,
        error => panic!("a call failed: {error:?}"),
    })
}

/// The supervisor's reasons to refuse a component.
pub fn bad_component() -> Exception {
    Exception::failed("malformed, or more than it may have")
}

pub fn over_limit() -> Exception {
    Exception::new(Kind::Overloaded, "more memory than the account has")
}

/// Move the capability in slot `from`, where it arrived, to the empty slot `to`.
fn keep(from: Option<usize>, to: usize) {
    let from = from.expect("a capability in the results");
    let kept = slot(to).move_from(slot(from));
    kept.expect("keep a capability");
}

/// `Supervisor.start` with `component`, which check's account pays for, with
/// `passed` (copied); the handle's slot and the first of its exports'
/// capabilities. A long description goes on a channel.
pub fn start(
    info: &Env,
    component: &Component,
    passed: &[usize],
) -> Result<(usize, usize), Exception> {
    let description = describe(component);
    let count = 1 + component.exports.len();
    let window = Window {
        space: process_slot::CNODE,
        first: slots::alloc_range(count).expect("slots"),
        count,
    };

    // The params' pointers to the component and to the list of what is passed.
    let capabilities = 2 + passed.len() * (1 + CAPABILITY_WORDS);
    let length = CALL_WORDS + 2 + description.len() + capabilities;
    let started = if length <= MAX_MESSAGE_LENGTH {
        let capability = info.supervisor;
        let mut supervisor = supervisor::Client(Object { capability, window });
        start_on(&mut supervisor, &mut WORDS.clone(), &description, passed)
    } else {
        with_channel(info.supervisor, window, |connection, supervisor, words| {
            let mut supervisor = supervisor::Client(connection.object(supervisor));
            start_on(&mut supervisor, words, &description, passed)
        })
    };
    slots::free_range(window.first, count);
    refused(started)
}

/// `start`, by whichever way `supervisor` is called.
fn start_on(
    supervisor: &mut supervisor::Client<impl Caller>,
    words: &mut [u64],
    description: &[u64],
    passed: &[usize],
) -> Result<(usize, usize), sap_rpc::Error> {
    let started = supervisor.start(words, |mut params, gives| {
        let set = described(description, |component| params.set_component(component));
        set.expect("start: a component");
        let mut list = params.init_passed(passed.len() as u32);
        for (i, &cap) in passed.iter().enumerate() {
            let mut entry = list.reborrow().get(i as u32);
            entry.give_capability(gives, sap_rpc::Give::copy(cap));
        }
    })?;

    let results = started.get()?;
    let exports = results.get_exports().expect("start: its exports");
    let capabilities = started.capabilities();
    let kept = slots::alloc_range(1 + exports.len() as usize).expect("slots");
    keep(results.instance_slot(&capabilities), kept);
    for (i, export) in exports.iter().enumerate() {
        keep(export.capability_slot(&capabilities), kept + 1 + i);
    }
    Ok((kept, kept + 1))
}

/// `Restartable.count` on `cap`: how many calls the serving process has
/// answered; or the call's error.
pub fn count(cap: usize) -> Result<u64, usize> {
    let mut out = [0; 4];
    let reply = endpoint::call(cap, restartable::COUNT, &[], &[], &mut out).map_err(|e| e.0)?;
    assert_eq!(reply.info.label(), 0, "count");
    let segment = [words::bytes(&out[..reply.info.length()])];
    let message = words::reader(&segment);
    Ok(message
        .get_root::<count_results::Reader>()
        .expect("count: the results")
        .get_calls())
}

/// `Restartable.crash` on `cap`: the call's error, as it never returns.
pub fn crash(cap: usize) -> Result<(), usize> {
    endpoint::call(cap, restartable::CRASH, &[], &[], &mut [])
        .map(drop)
        .map_err(|e| e.0)
}

/// How an instance ended, as `wait` reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ended {
    Exited(u64),
    Faulted(u64),
    Stopped,
    NotStarted(StartFailure),
}

/// `wait` on `handle`: how the instance ended. The kernel answers a call through an empty
/// slot with the error `FAILED_LOOKUP`.
pub fn wait(handle: usize) -> Result<Ended, sap_rpc::Error> {
    let mut words = WORDS;
    let mut instance = instance::Client(Object::new(handle));
    let ended = instance.wait(&mut words, |_, _| ())?;
    let end = ended.get()?.get_end().expect("wait: the results");
    Ok(match end.which().expect("wait: how it ended") {
        end::Exited(code) => Ended::Exited(code),
        end::Faulted(fault) => Ended::Faulted(fault),
        end::Stopped(()) => Ended::Stopped,
        end::NotStarted(why) => Ended::NotStarted(why.expect("wait: why it didn't start")),
    })
}

pub fn stop(handle: usize) {
    let mut words = WORDS;
    let mut instance = instance::Client(Object::new(handle));
    let stopped = instance.stop(&mut words, |_, _| ());
    stopped.expect("stop");
}

pub fn finish(handle: usize) {
    let mut words = WORDS;
    let mut instance = instance::Client(Object::new(handle));
    let finished = instance.finish(&mut words, |_, _| ());
    finished.expect("finish");
}

/// How long it takes from starting `component`, whose export counts its calls, with
/// `passed` until it answers one, in units of the time counter: for doing something at all
/// stages of that.
pub fn time_to_start(info: &Env, component: &Component, passed: &[usize]) -> u64 {
    let begun = sys::time();
    let (handle, service) = start(info, component, passed).expect("start");
    assert_eq!(count(service), Ok(1), "it runs");
    let took = sys::time() - begun;

    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);
    took
}

/// Let others run for `ticks` of the time counter.
pub fn yield_for(ticks: u64) {
    let start = sys::time();
    while sys::time() - start < ticks {
        sys::yield_now();
    }
}

/// `Supervisor.compose`, which check's account pays for, with `passed` (copied):
/// the capability to add to the composition and its handle.
pub fn compose(info: &Env, passed: &[usize]) -> Result<(usize, usize), Exception> {
    let window = Window {
        space: process_slot::CNODE,
        first: slots::alloc_range(2).expect("slots"),
        count: 2,
    };
    let mut supervisor = supervisor::Client(Object {
        capability: info.supervisor,
        window,
    });
    let mut words = WORDS;
    let composed = supervisor.compose(&mut words, |params, gives| {
        let mut list = params.init_passed(passed.len() as u32);
        for (i, &cap) in passed.iter().enumerate() {
            let mut entry = list.reborrow().get(i as u32);
            entry.give_capability(gives, sap_rpc::Give::copy(cap));
        }
    });

    let kept = refused(composed).map(|composed| {
        let results = composed.get().expect("compose: the results");
        let capabilities = composed.capabilities();
        let kept = slots::alloc_range(2).expect("slots");
        keep(results.compositions_slot(&capabilities), kept);
        keep(results.instance_slot(&capabilities), kept + 1);
        (kept, kept + 1)
    });
    slots::free_range(window.first, window.count);
    kept
}

/// `Compositions.add` of `component` on `cap`.
pub fn add(cap: usize, component: &Component) -> Result<(), Exception> {
    refused(add_to(Object::new(cap), component))
}

/// The same on `object`, whatever answers there.
pub fn add_to(object: Object, component: &Component) -> Result<(), sap_rpc::Error> {
    let description = describe(component);
    let mut words = WORDS;
    let mut compositions = compositions::Client(object);
    let added = compositions.add(&mut words, |mut params, _| {
        let set = described(&description, |component| params.set_component(component));
        set.expect("add: a component");
    });
    added.map(drop)
}

/// `Compositions.enact` on `cap`.
pub fn enact(cap: usize) -> Result<(), Exception> {
    let mut words = WORDS;
    let mut compositions = compositions::Client(Object::new(cap));
    refused(compositions.enact(&mut words, |_, _| ()).map(drop))
}

/// A counter's bootstrap message and its length: imports `service` then
/// `log`.
fn counter(calls: u32) -> ([u8; 128], usize) {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<counter_bootstrap::Builder>();
    bootstrap.set_service(0);
    bootstrap.set_log(1);
    bootstrap.set_calls(calls);
    let segments = message.get_segments_for_output();
    // Copied out: the allocator zeroes its buffer when the message goes.
    let mut bytes = [0; 128];
    bytes[..segments[0].len()].copy_from_slice(segments[0]);
    (bytes, segments[0].len())
}

/// Compositions made at runtime (`Supervisor.compose`): members routed to
/// each other by name and to the caller's own imports, ended by the member
/// whose end ends it, with what still runs stopped and the memory back;
/// and the refusals.
pub fn check_compose(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let (cap, handle) = compose(info, &[]).expect("compose");
    let (server_bootstrap, server_len) = peer_bootstrap(Mode::Restartable, 0);
    let server = Component {
        routes: &[To::Serve],
        exports: &["service"],
        on_end: OnEnd::Restart,
        ..Component::new("server", &info.peer_hash, &server_bootstrap[..server_len])
    };
    assert_eq!(add(cap, &server), Ok(()), "a server");
    let (client_bootstrap, client_len) = counter(2);
    let client = Component {
        routes: &[To::Client("server", "service"), To::Client("log", "log")],
        on_end: OnEnd::EndComposition,
        ..Component::new(
            "client",
            &info.counter_hash,
            &client_bootstrap[..client_len],
        )
    };
    let bad = Err(bad_component());
    assert_eq!(
        add(
            cap,
            &Component {
                routes: &[To::Held("asidPool")],
                ..client
            }
        ),
        bad,
        "what the supervisor holds"
    );
    assert_eq!(
        add(cap, &client),
        Ok(()),
        "a client of the server and of the caller's log"
    );
    assert_eq!(add(cap, &client), bad, "a name in use");
    assert_eq!(enact(cap), Ok(()), "enact");
    assert_eq!(
        wait(handle),
        Ok(Ended::Exited(0)),
        "the client's end ends the composition"
    );
    assert!(
        slot(cap).identify().is_err(),
        "an ended composition takes no more members"
    );
    assert_eq!(
        used(),
        before,
        "the server is stopped and the memory comes back"
    );

    // Routes are checked when it starts, as a client may come before its
    // server: nothing starts if one names an export that isn't a member's
    // or the caller's, or a part of one that has none or isn't the caller's.
    let missing = [
        To::Client("nobody", "service"),
        To::Client("memory", "account"),
        To::Part("server", "service", 1),
        To::Part("log", "log", 1),
    ];
    for route in missing {
        let (cap, handle) = compose(info, &[]).expect("compose");
        assert_eq!(add(cap, &server), Ok(()), "a server");
        let orphan = Component {
            routes: &[route, To::Client("log", "log")],
            ..client
        };
        assert_eq!(
            add(cap, &orphan),
            Ok(()),
            "a client added before its server"
        );
        assert_eq!(
            enact(cap),
            bad,
            "an export, or a part, that isn't a member's or the caller's"
        );
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped));
    }
    assert_eq!(used(), before, "refused compositions cost nothing");

    // Stopped before it ends.
    let (cap, handle) = compose(info, &[]).expect("compose");
    assert_eq!(add(cap, &server), Ok(()), "a server");
    assert_eq!(enact(cap), Ok(()), "enact");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    assert_eq!(used(), before, "a stopped composition's memory comes back");
    println!(
        "compositions made at runtime route their members to each other and to the caller's \
         imports, end with the member that ends them, and give the memory back"
    );
}

/// Compositions that end in good order (`Instance.finish`): each member is asked, or
/// stopped if it can't be, and only once those that use its exports have ended.
pub fn check_finish(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let (serves, serves_len) = peer_bootstrap(Mode::Restartable, 0);
    let (calls, calls_len) = peer_bootstrap(Mode::CallWhenAsked, 0);
    let (crashes, crashes_len) = peer_bootstrap(Mode::CrashWhenAsked, 0);
    let peer = |name, bootstrap| Component::new(name, &info.peer_hash, bootstrap);
    let server = Component {
        routes: &[To::Serve],
        exports: &["service"],
        on_end: OnEnd::Restart,
        ..peer("server", &serves[..serves_len])
    };
    let to_server = To::Client("server", "service");
    let client = Component {
        routes: &[to_server],
        finishes: true,
        on_end: OnEnd::EndComposition,
        ..peer("client", &calls[..calls_len])
    };

    // Its calls once it is asked still reach the server, whichever was added first and
    // however far they have come in starting. How it ended is how the composition did.
    let mut finished = 0;
    let took = time_to_start(info, &server, &[]);
    for turn in 0..16 {
        let (cap, handle) = compose(info, &[]).expect("compose");
        let members = if turn % 2 == 0 {
            [&server, &client]
        } else {
            [&client, &server]
        };
        for member in members {
            assert_eq!(add(cap, member), Ok(()), "a member");
        }
        assert_eq!(enact(cap), Ok(()), "enact");
        // In the end it has three times as long as one of them needs.
        yield_for(took * turn / 5);
        finish(handle);
        let late = slot(cap).identify();
        assert!(late.is_err(), "it takes no more members");
        finish(handle);
        match wait(handle) {
            Ok(Ended::Exited(5)) => finished += 1,
            // It hadn't started yet.
            Ok(Ended::Stopped) => (),
            other => panic!("a client that calls its server at the end: {other:?}"),
        }
    }
    assert!(finished > 0, "none ran when it was asked");

    // Two that need each other: the first one still has the second.
    let one = Component {
        routes: &[To::Client("two", "service"), To::Serve],
        exports: &["service"],
        name: "one",
        ..client
    };
    let two = Component {
        routes: &[To::Serve, To::Client("one", "service")],
        name: "two",
        ..server
    };
    assert_eq!(finish_running(info, &[one, two]), Ended::Exited(5));

    // One that faults when it is asked isn't started again.
    let faulty = Component {
        finishes: true,
        on_end: OnEnd::Restart,
        exports: &["service"],
        routes: &[To::Serve],
        ..peer("faulty", &crashes[..crashes_len])
    };
    let ended = finish_running(info, &[faulty]);
    assert!(matches!(ended, Ended::Faulted(_)), "{ended:?}");

    // Calls on a server that ended for good before its client fail.
    let (exits, exits_len) = peer_bootstrap(Mode::Exit(0), 0);
    let gone = Component {
        bootstrap: &exits[..exits_len],
        on_end: OnEnd::Forget,
        ..server
    };
    assert_eq!(finish_running(info, &[gone, client]), Ended::Exited(1));

    // One that never listens is for whoever waits to stop.
    let deaf = Component {
        finishes: true,
        name: "deaf",
        ..server
    };
    let (handle, export) = start(info, &deaf, &[]).expect("start");
    assert_eq!(count(export), Ok(1), "it runs");
    finish(handle);
    assert_eq!(count(export), Ok(2), "it still does");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));

    // Without any member that was started.
    let (cap, handle) = compose(info, &[]).expect("compose");
    assert_eq!(add(cap, &server), Ok(()), "a server");
    finish(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped), "nothing was started");
    assert_eq!(used(), before, "the memory comes back");
    println!(
        "compositions end in good order: clients before their servers, each asked to finish \
         if it can ({finished} of 16 ran by then)"
    );
}

/// How a composition of `members` ends in good order if its first member to end is running
/// when it is asked. It is only stopped if it isn't yet: then, once more, after longer.
fn finish_running(info: &Env, members: &[Component]) -> Ended {
    let mut wait_for = info.timer_hz / 50;
    loop {
        let (cap, handle) = compose(info, &[]).expect("compose");
        for member in members {
            assert_eq!(add(cap, member), Ok(()), "a member");
        }
        assert_eq!(enact(cap), Ok(()), "enact");
        yield_for(wait_for);
        finish(handle);
        let ended = wait(handle).expect("wait");
        if ended != Ended::Stopped || wait_for > 4 * info.timer_hz {
            return ended;
        }
        wait_for *= 2;
    }
}

/// Starting a component leaves nothing behind, in the supervisor's own memory
/// either, which no account of check's shows: after a few, the machine has as
/// much in use as after many more.
fn check_starts_leave_nothing(info: &Env) {
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(7), 0);
    let exits = Component::new("exits", &info.peer_hash, &bootstrap[..len]);
    let held_after = |rounds| {
        for _ in 0..rounds {
            let (handle, _) = start(info, &exits, &[]).expect("start");
            assert_eq!(wait(handle), Ok(Ended::Exited(7)), "an exit");
            slots::free(handle);
        }
        let books = account::machine_memory(info.memory_status);
        books.expect("the status").held
    };
    let few = held_after(4);
    assert_eq!(held_after(40), few, "what the machine holds");
}

/// The Supervisor interface: start `peer` by its hash, paid from check's
/// account; hear how it ended (an exit code, a fault, a stop) and see the
/// memory come back; each kind of route; restart behind an export of its
/// own; and the refusals.
pub fn check_instances(info: &Env) {
    let peer = info.peer_hash;
    check_starts_leave_nothing(info);
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();

    // An exit code; the memory comes back; the handle goes.
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(7), 0);
    let exits = Component::new("exits", &peer, &bootstrap[..len]);
    let (handle, _) = start(info, &exits, &[]).expect("start");
    assert_eq!(wait(handle), Ok(Ended::Exited(7)), "an exit");
    assert_eq!(used(), before, "the caller's memory comes back");
    assert_eq!(
        wait(handle),
        Err(sap_rpc::Error::Kernel(Error(error::FAILED_LOOKUP))),
        "the handle is gone after the wait"
    );

    // A fault.
    let (bootstrap, len) = peer_bootstrap(Mode::Crash, 0);
    let (handle, _) = start(
        info,
        &Component::new("crashes", &peer, &bootstrap[..len]),
        &[],
    )
    .expect("start");
    assert_eq!(
        wait(handle),
        Ok(Ended::Faulted(fault::VM as u64)),
        "a fault"
    );

    // A panic is an exit like any other: this one misses its imports.
    let panics = Component::new("panics", &info.counter_hash, &[]);
    let (handle, _) = start(info, &panics, &[]).expect("start");
    let panicked = Ended::Exited(parent::PANICKED as u64);
    assert_eq!(wait(handle), Ok(panicked), "a panic");

    // A passed capability: an endpoint of check's, which the peer serves;
    // the caller pays while it runs; then a stop.
    let region = untyped_at_least(info, 16);
    let ep = slots::alloc().expect("slot");
    expect(
        "endpoint",
        untyped::retype(region, object::ENDPOINT, 0, slot(ep), 1),
        Ok(()),
    );
    let (bootstrap, len) = peer_bootstrap(Mode::Restartable, 0);
    let serves = Component {
        routes: &[To::Passed(0)],
        ..Component::new("serves", &peer, &bootstrap[..len])
    };
    let (handle, _) = start(info, &serves, &[ep]).expect("start with a passed capability");
    assert_eq!(count(ep), Ok(1), "the peer serves the passed endpoint");
    assert!(used() >= before + (1 << 20), "the caller pays for it");
    assert_eq!(
        start(info, &serves, &[ep]).err(),
        Some(bad_component()),
        "a name already running"
    );
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped), "a stop");
    assert_eq!(used(), before);

    check_failing(info);

    // An export of its own, restarted behind it.
    let restarts = Component {
        routes: &[To::Serve],
        exports: &["service"],
        on_end: OnEnd::Restart,
        ..Component::new("restarts", &peer, &bootstrap[..len])
    };
    let (handle, service) = start(info, &restarts, &[]).expect("start with an export");
    assert_eq!(
        count(service),
        Ok(1),
        "the caller gets a capability to the export"
    );
    assert_eq!(crash(service), Err(error::NO_REPLY));
    assert_eq!(count(service), Ok(1), "restarted behind its export");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    assert!(
        slot(service).identify().is_err(),
        "a stopped instance's exports go"
    );
    assert_eq!(used(), before, "its exports' memory comes back");

    check_two_exports(info);

    // Exports the caller imports itself, re-badged; the Supervisor interface.
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(0), 0);
    let imports = Component {
        routes: &[
            To::Client("log", "log"),
            To::Client("restartable", "service"),
            To::Supervisor,
        ],
        ..Component::new("imports", &peer, &bootstrap[..len])
    };
    let (handle, _) = start(info, &imports, &[]).expect("start with the caller's exports");
    assert_eq!(wait(handle), Ok(Ended::Exited(0)));

    // Ending its composition, which is its own: not the boot.
    let (bootstrap5, len5) = peer_bootstrap(Mode::Exit(5), 0);
    let ends = Component {
        on_end: OnEnd::EndComposition,
        ..Component::new("ends", &peer, &bootstrap5[..len5])
    };
    let (handle, _) = start(info, &ends, &[]).expect("start one that ends its composition");
    assert_eq!(wait(handle), Ok(Ended::Exited(5)));

    check_unstartable(info);

    // Refusals.
    let try_start = |component: &Component| start(info, component, &[]).err();
    let bad = Some(bad_component());
    let base = Component::new("refused", &peer, &bootstrap[..len]);
    assert_eq!(
        try_start(&Component {
            image_hash: &peer[..31],
            ..base
        }),
        bad,
        "a short hash"
    );
    // As many as would leave no room in the supervisor's message to the loader.
    for parameters in [33 * 8, 900, 4000] {
        let long = Component { parameters, ..base };
        assert_eq!(try_start(&long), bad, "long parameters for its loader");
    }
    assert_eq!(
        try_start(&Component {
            routes: &[To::Client("memory", "account")],
            ..base
        }),
        bad,
        "an export the caller doesn't import"
    );
    assert_eq!(
        try_start(&Component {
            routes: &[To::Held("asidPool")],
            ..base
        }),
        bad,
        "what the supervisor holds"
    );
    assert_eq!(
        try_start(&Component {
            routes: &[To::Passed(0)],
            ..base
        }),
        bad,
        "a capability not passed"
    );
    assert_eq!(
        try_start(&Component {
            routes: &[To::Serve],
            ..base
        }),
        bad,
        "its endpoint, without an export"
    );
    assert_eq!(
        try_start(&Component {
            reservation: 1 << 30,
            ..base
        }),
        Some(over_limit()),
        "more than the caller has"
    );
    // `check` may have programs run at up to the priority of a driver.
    for (priority, max_priority) in [(DRIVER_PRIORITY + 1, 0), (0, DRIVER_PRIORITY + 1)] {
        let above = Component {
            priority,
            max_priority,
            ..base
        };
        assert_eq!(try_start(&above), bad, "above the caller's highest");
    }
    // No component at all.
    let mut words = WORDS;
    let mut supervisor = supervisor::Client(Object::new(info.supervisor));
    let nothing = supervisor.start(&mut words, |_, _| ()).map(drop);
    assert_eq!(refused(nothing), Err(bad_component()), "no component");
    assert_eq!(used(), before, "refusals cost nothing");

    expect("revoke", slot(region).revoke(), Ok(()));
    println!(
        "the Supervisor interface starts components with the caller's memory and capabilities, \
         restarts them behind their exports, reports exits, faults and stops, and gives the \
         memory back"
    );
}

/// The log, an export of the supervisor's: it refuses an unknown method
/// and malformed text, and the supervisor names a client only to the
/// server it is a client of, so `check`, which serves nothing, learns
/// nobody's name.
pub fn check_log(info: &Env) {
    let mut log = Object::new(info.log);
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let unknown = Method {
        interface: log::INTERFACE,
        ordinal: 7,
    };
    let answer = log
        .call::<write_params::Owned, write_results::Owned>(unknown, &mut words, |_, _| ())
        .map(drop);
    let kind = match answer {
        Err(sap_rpc::Error::Exception(exception)) => Some(exception.kind),
        _ => None,
    };
    assert_eq!(
        kind,
        Some(Kind::Unimplemented),
        "the log should refuse an unknown method"
    );

    // Text that isn't UTF-8.
    let answer = log::Client(log)
        .write(&mut words, |mut params, _| {
            params.set_text(capnp::text::Reader(b"\xff\xfe"));
        })
        .map(drop);
    assert!(
        matches!(answer, Err(sap_rpc::Error::Exception(e)) if e.kind == Kind::Failed),
        "the log should refuse what isn't text"
    );

    let label = |r: Result<endpoint::Received, Error>| r.expect("a call").info.label();
    let mut out = [0; 8];
    let asked = endpoint::call(process_slot::PARENT, parent::CLIENT, &[1], &[], &mut out);
    assert_eq!(
        label(asked),
        parent::NO_SUCH_CLIENT,
        "the supervisor should name clients only to their server"
    );
    println!(
        "the log refuses unknown methods and what isn't text; the supervisor names a client only \
         to its server"
    );
}

/// A component with several exports can tell which one each call is for.
fn check_two_exports(info: &Env) {
    let (bootstrap, len) = peer_bootstrap(Mode::TellExports, 0);
    let two = Component {
        routes: &[To::Serve],
        exports: &["first", "second"],
        ..Component::new("two", &info.peer_hash, &bootstrap[..len])
    };
    let twice = Component {
        exports: &["first", "first"],
        ..two
    };
    let twice = start(info, &twice, &[]).err();
    let bad = Some(bad_component());
    assert_eq!(twice, bad, "two exports with one name");

    let (handle, first) = start(info, &two, &[]).expect("start with two exports");
    for (export, number) in [(first, 0), (first + 1, 1), (first, 0)] {
        let reply = endpoint::call(export, 0, &[], &[], &mut []).expect("call an export");
        assert_eq!(reply.info.label(), number, "which export a call is for");
    }
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
}

/// One that always fails is started again later each time, then not any more; one
/// that waits for that can be stopped. The supervisor serves others meanwhile.
fn check_failing(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(3), 0);
    let fails = Component {
        on_end: OnEnd::Restart,
        ..Component::new("fails", &info.peer_hash, &bootstrap[..len])
    };

    let begun = sys::time();
    let hundredths = || (sys::time() - begun) * 100 / info.timer_hz;
    let (handle, _) = start(info, &fails, &[]).expect("start");
    let stopped = Component {
        name: "stopped",
        ..fails
    };
    let (stopped, _) = start(info, &stopped, &[]).expect("start");

    // It has waited 5 + 10 + 20 by now, and will for 40 more.
    while hundredths() < 50 {
        sys::yield_now();
    }
    stop(stopped);
    assert_eq!(wait(stopped), Ok(Ended::Stopped), "stopped while it waits");

    // 80 more, and it has failed too often.
    assert_eq!(wait(handle), Ok(Ended::Exited(3)), "it keeps failing");
    let took = hundredths();
    assert!((155..400).contains(&took), "it took {took} hundredths");
    assert_eq!(used(), before, "their memory comes back");
}

/// Components that can't be made to run: how they ended says why, with an end that
/// `restart` doesn't start again either. One stopped before it runs gives its memory back
/// as others do, whatever it was at.
fn check_unstartable(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(0), 0);
    let base = Component {
        on_end: OnEnd::Restart,
        ..Component::new("unstartable", &info.peer_hash, &bootstrap[..len])
    };
    let unknown = Component {
        image_hash: &[0; 32],
        ..base
    };
    // With nothing of its account left for its process.
    let small = Component {
        reservation: 0,
        limit: 1 << 16,
        ..base
    };
    let large_stack = Component {
        stack_pages: u16::MAX,
        ..base
    };
    let foreign = Component { format: 1, ..base };
    for (component, why) in [
        (unknown, StartFailure::NoSuchImage),
        (foreign, StartFailure::UnknownFormat),
        (small, StartFailure::TooLittleMemory),
        (large_stack, StartFailure::TooLittleMemory),
    ] {
        let (handle, _) = start(info, &component, &[]).expect("start");
        assert_eq!(wait(handle), Ok(Ended::NotStarted(why)));
        assert_eq!(used(), before, "its memory comes back");
    }

    // Each a little later than the one before, so that some are stopped before the loader
    // has them, some while it loads them, and some when they run.
    let (bootstrap, len) = peer_bootstrap(Mode::Restartable, 0);
    let served = Component {
        routes: &[To::Serve],
        exports: &["service"],
        on_end: OnEnd::Restart,
        ..Component::new("stopped", &info.peer_hash, &bootstrap[..len])
    };
    let took = time_to_start(info, &served, &[]);
    for turn in 0..60 {
        let (handle, _) = start(info, &served, &[]).expect("start");
        yield_for(took * turn / 45);
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped), "stopped early");
        assert_eq!(used(), before, "its memory comes back");
    }

    // One that starts another and fails, again and again: what it started goes with it,
    // loaded or not, before it starts again.
    let mut scratch = [0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<peer_bootstrap::Builder>();
    bootstrap.set_endpoint(0);
    let started = describe(&Component {
        reservation: 0,
        ..served
    });
    let mut mode = bootstrap.init_mode();
    mode.set_start_and_fail(as_bytes(&started));
    let starter = Component {
        routes: &[To::Supervisor],
        on_end: OnEnd::Restart,
        reservation: 4 << 20,
        // For what it starts.
        max_priority: PROGRAM_PRIORITY,
        ..Component::new(
            "starter",
            &info.peer_hash,
            message.get_segments_for_output()[0],
        )
    };
    let (handle, _) = start(info, &starter, &[]).expect("start");
    assert_eq!(wait(handle), Ok(Ended::Exited(3)), "it keeps failing");
    assert_eq!(used(), before, "all their memory comes back");
}

/// Restart: a service the supervisor restarts when it fails keeps its
/// export, so the same capability reaches the new process; a call the old
/// one died in gets no reply, and the new one starts afresh.
pub fn check_restart(info: &Env) {
    let service = info.restartable;
    assert_eq!(
        (count(service), count(service)),
        (Ok(1), Ok(2)),
        "the service counts its calls"
    );
    assert_eq!(
        crash(service),
        Err(error::NO_REPLY),
        "a call the service died in gets no reply"
    );
    assert_eq!(
        count(service),
        Ok(1),
        "the restarted service starts afresh, on the same capability"
    );
    assert_eq!(crash(service), Err(error::NO_REPLY));
    assert_eq!(
        (count(service), count(service)),
        (Ok(1), Ok(2)),
        "and again"
    );
    println!(
        "a failed service restarts behind the same capability; the call it died in gets no reply"
    );
}
