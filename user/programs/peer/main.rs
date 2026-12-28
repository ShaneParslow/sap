//! A second program, which `check` loads into processes of its own, to check
//! IPC between address spaces. Its bootstrap message (`PeerBootstrap` in
//! `peer.capnp`) picks what it does:
//! - `call`: a call over an endpoint and an isolation check;
//! - `echoWords`, `serveEcho`, `misbehave`, `sumBytes`, `echoMessages`,
//!   `exchange`, `answerThenCrash`: the other end of a channel (`channels`);
//! - `serveCalls`, `serveOpened`: a server of `Calls` (`calls`);
//! - `serveGate`, `relayGate`: servers of `Gate`, which answers calls later (`gates`);
//! - `openAndCrash`: a client that faults with calls on their way;
//! - `exit` and `crash`: exit with a code, or fault, for checking how a
//!   process manager hears of either;
//! - `restartable`: serve an export until asked to fault, for checking that
//!   its supervisor restarts it;
//! - `callWhenAsked` and `crashWhenAsked`: end, or fault, once asked to finish.
//!
//! It starts the runtime, and with it a heap, only for channels that a server or its
//! supervisor makes: Cap'n Proto messages are built in a fixed buffer.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

/// Generated from the component schemas of `peer`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod peer_capnp {
        include!(concat!(env!("OUT_DIR"), "/peer/peer_capnp.rs"));
    }
}

mod calls;
mod channels;
mod gates;
mod others;

use capnp::message::{Builder, Reader, ReaderOptions, SegmentArray, SingleSegmentAllocator};
use components::peer_capnp::peer_bootstrap;
use components::peer_capnp::peer_bootstrap::mode::{self, Which as Mode};
use sap_interfaces::methods::restartable;
use sap_interfaces::restartable_capnp::restartable::count_results;
use sap_interfaces::rpc::{instance, supervisor};
use sap_interfaces::supervisor_capnp::component;
use sap_interfaces::words;
use sap_process::{Startup, parent, process_slot};
use sap_ring::as_bytes_mut;
use sap_rpc::{Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::address::mapped;
use sap_rt::slots::slot;
use sap_rt::{account, endpoint, println, startup, tcb, untyped};

/// What the bootstrap message gives: capabilities as slots of this
/// process's CNode.
#[derive(Clone, Copy)]
struct Peer {
    endpoint: usize,
    data_pages: usize,
    notification: usize,
    doorbell: usize,
    reply: usize,
    /// The CNodes capabilities come from and go to (`peer.capnp`).
    take_from: usize,
    put_into: usize,
    /// The first of the empty slots.
    free: usize,
    /// The first of the free addresses, where the parent maps the channel's rings.
    rings: usize,
}

/// Why the bootstrap message couldn't be used.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "the fields are read by Debug, in the panic message"
)]
enum BadBootstrap {
    Message(capnp::Error),
    NoImport(u32),
}

impl From<capnp::Error> for BadBootstrap {
    fn from(e: capnp::Error) -> Self {
        Self::Message(e)
    }
}

impl From<capnp::NotInSchema> for BadBootstrap {
    fn from(e: capnp::NotInSchema) -> Self {
        Self::Message(e.into())
    }
}

/// What the bootstrap message says: the mode, and the capabilities it needs.
fn read<'a>(
    bootstrap: peer_bootstrap::Reader<'a>,
    startup: &'static Startup,
) -> Result<(mode::WhichReader<'a>, Peer), BadBootstrap> {
    let import = |index: u32| startup::import(startup, index).ok_or(BadBootstrap::NoImport(index));
    let mode = bootstrap.get_mode().which()?;
    let nothing = Peer {
        endpoint: 0,
        data_pages: 0,
        notification: 0,
        doorbell: 0,
        reply: 0,
        take_from: 0,
        put_into: 0,
        free: 0,
        rings: 0,
    };
    let channel = bootstrap.get_channel();
    let peer = match mode {
        Mode::Exit(_) | Mode::Crash(()) => nothing,
        Mode::Call(())
        | Mode::Restartable(())
        | Mode::ServeOpened(())
        | Mode::OpenAndCrash(())
        | Mode::KeepChannels(())
        | Mode::TellExports(())
        | Mode::AskOthers(())
        | Mode::OpenAndExit(())
        | Mode::OpenAndStay(())
        | Mode::CallWhenAsked(())
        | Mode::CrashWhenAsked(())
        | Mode::ServeGate(())
        | Mode::RelayGate(())
        | Mode::StartAndExit(_)
        | Mode::StartAndFail(_) => Peer {
            endpoint: import(bootstrap.get_endpoint())?,
            free: startup.free.start,
            ..nothing
        },
        Mode::EchoWords(())
        | Mode::ServeEcho(())
        | Mode::Misbehave(())
        | Mode::SumBytes(())
        | Mode::EchoMessages(())
        | Mode::Exchange(())
        | Mode::AnswerThenCrash(())
        | Mode::AnswerCalls(())
        | Mode::ServeCalls(()) => Peer {
            endpoint: import(bootstrap.get_endpoint())?,
            data_pages: channel.get_data_pages() as usize,
            notification: import(channel.get_notification())?,
            doorbell: import(channel.get_doorbell())?,
            reply: import(channel.get_reply())?,
            take_from: import(channel.get_take_from())?,
            put_into: import(channel.get_put_into())?,
            free: startup.free.start,
            rings: startup.addresses.start,
        },
    };
    Ok((mode, peer))
}

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader.get_root().expect("peer: bootstrap message");
    let (mode, peer) = read(bootstrap, startup).expect("peer: bootstrap message");

    match mode {
        Mode::Call(()) => call_parent(peer.endpoint),
        Mode::EchoWords(()) => channels::echo_words(peer),
        Mode::ServeEcho(()) => channels::serve_echo(peer),
        Mode::Misbehave(()) => channels::misbehave(peer),
        Mode::SumBytes(()) => channels::sum_bytes(peer),
        Mode::EchoMessages(()) => channels::echo_messages(peer),
        Mode::Exchange(()) => channels::exchange(peer),
        Mode::AnswerThenCrash(()) => {
            channels::answer_once(peer);
            crash();
        }
        Mode::AnswerCalls(()) => channels::answer_calls(peer),
        Mode::ServeCalls(()) => calls::serve(peer),
        Mode::ServeOpened(()) => calls::serve_opened(peer, startup),
        Mode::OpenAndCrash(()) => {
            calls::write_to_log(peer, startup);
            crash();
        }
        Mode::KeepChannels(()) => calls::keep_channels(peer),
        Mode::OpenAndExit(()) => calls::open_and_exit(peer, startup),
        Mode::OpenAndStay(()) => calls::open_and_stay(peer, startup),
        Mode::StartAndExit(it) => start_and_exit(peer, it.expect("peer: a component"), true),
        Mode::StartAndFail(it) => start_and_exit(peer, it.expect("peer: a component"), false),
        Mode::Exit(code) => sap_rt::exit(code as usize),
        Mode::Crash(()) => crash(),
        Mode::Restartable(()) => restartable(peer),
        Mode::CallWhenAsked(()) => {
            wait_to_finish(peer);
            let answer = endpoint::call(peer.endpoint, restartable::COUNT, &[], &[], &mut [0; 4]);
            let is_answered = answer.is_ok_and(|answer| answer.info.label() == 0);
            sap_rt::exit(if is_answered { 5 } else { 1 })
        }
        Mode::CrashWhenAsked(()) => {
            wait_to_finish(peer);
            crash();
        }
        Mode::TellExports(()) => tell_exports(peer),
        Mode::AskOthers(()) => {
            let remote = startup::import(startup, bootstrap.get_remote());
            others::serve(peer, startup, remote.expect("peer: the remote object"))
        }
        Mode::ServeGate(()) => gates::serve(peer, startup),
        Mode::RelayGate(()) => gates::relay(peer, startup),
    }
    loop {
        let _ = tcb::suspend(process_slot::TCB);
    }
}

fn crash() {
    // SAFETY: deliberately reads an address nothing is mapped at.
    let _ = unsafe { core::ptr::read_volatile(mapped::<usize>(0x1000)) };
}

/// Wait until the peer is asked to finish.
fn wait_to_finish(peer: Peer) {
    sap_rt::parent::notification(peer.free).expect("peer: its notification");
    sap_rt::parent::wait_to_finish(peer.free).expect("peer: wait");
}

/// Start the component that `description` has, a message, and exit: once it has ended,
/// with 0 if both worked, or without waiting for it (`waits`), with 3.
fn start_and_exit(peer: Peer, description: &[u8], waits: bool) {
    let segments = [description];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let component = reader.get_root::<component::Reader>();
    let component = component.expect("peer: a component");

    let mut supervisor = supervisor::Client(Object {
        capability: peer.endpoint,
        window: Window {
            space: process_slot::CNODE,
            first: peer.free,
            count: 1,
        },
    });
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let started = supervisor.start(&mut words, |mut params, _| {
        let set = params.set_component(component);
        set.expect("peer: a component that can be read");
    });
    let started = started.expect("peer: start");
    if !waits {
        sap_rt::exit(3);
    }
    let results = started.get().expect("peer: start's results");
    let handle = results.instance_slot(&started.capabilities());

    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut instance = instance::Client(Object::new(handle.expect("peer: a handle")));
    let ended = instance.wait(&mut words, |_, _| ());
    sap_rt::exit(ended.is_err() as usize)
}

/// Make a reply object, from a page of this process's account, with the two
/// slots from `free`; its slot, the second.
fn reply_object(free: usize) -> usize {
    account::allocate(process_slot::ACCOUNT, 12, slot(free)).expect("peer: a page of its account");
    untyped::retype(free, object::REPLY, 0, slot(free + 1), 1).expect("peer: reply object");
    free + 1
}

/// Serve `Restartable` on `peer.endpoint`, for checking restart: `count`
/// answers how many calls this process has answered, `crash` faults. Its
/// supervisor starts it again with a count of 0.
fn restartable(peer: Peer) {
    // A parent answers what it doesn't understand, too, or it would hear nothing more.
    const UNKNOWN: usize = 0x1ff;
    let refused = endpoint::call(process_slot::PARENT, UNKNOWN, &[], &[], &mut []);
    let label = refused.expect("peer: an answer").info.label();
    assert_ne!(label, 0, "peer: something the parent doesn't know");

    let answer = reply_object(peer.free);
    let mut answered = 0;
    loop {
        let message = endpoint::recv(peer.endpoint, answer, &mut []).expect("peer: receive");
        match message.info.label() {
            restartable::COUNT => {
                answered += 1;
                let mut scratch = [0u64; 4];
                let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
                let mut results = Builder::new(&mut allocator);
                results
                    .init_root::<count_results::Builder>()
                    .set_calls(answered);
                let mut out = [0; 4];
                let n = words::pack(&results, &mut out).expect("peer: count results fit");
                let _ = endpoint::reply(answer, 0, &out[..n], &[]);
            }
            restartable::CRASH => crash(),
            _ => {
                let _ = endpoint::reply(answer, 1, &[], &[]);
            }
        }
    }
}

/// Answer each call on `peer.endpoint` with the number of the export it is for, as
/// the label.
fn tell_exports(peer: Peer) {
    let answer = reply_object(peer.free);
    loop {
        let message = endpoint::recv(peer.endpoint, answer, &mut []).expect("peer: receive");
        let export = parent::export_called(message.badge);
        let export = export.expect("peer: a call from a client");
        let _ = endpoint::reply(answer, export, &[], &[]);
    }
}

/// A call across address spaces, with words through both IPC buffers, then
/// a read of the parent's memory, which faults to the parent.
fn call_parent(ep: usize) {
    println!("peer: running in its own address space");
    let mut out = [0; 6];
    let reply = endpoint::call(ep, 1, &[1, 2, 3, 4, 5, 6], &[], &mut out).expect("peer: call");
    let sum: u64 = out[..reply.info.length()].iter().sum();
    // The answer is an address that something is mapped at in the parent only.
    let mut address = [0];
    endpoint::call(ep, 2, &[sum], &[], &mut address).expect("peer: report");
    // SAFETY: deliberately touches an address this process can't reach.
    let _ = unsafe { core::ptr::read_volatile(mapped::<usize>(address[0] as usize)) };
    println!("peer: read the parent's memory (isolation broken)");
}
