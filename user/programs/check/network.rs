//! The program `network` (`user/programs/network`), on the machine's first Ethernet device:
//! connections to a program that sends back what it gets, calls that must fail, and what
//! clients leave behind.
//!
//! The network is the one that QEMU makes up, as `tools/qemu.sh` has it. That others connect
//! to sap is for the checks from Linux (`~/src/sap-linux`).

use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::echo::pattern;
use sap_interfaces::random_capnp::random::TYPE_ID as RANDOM_DEVICE;
use sap_interfaces::rpc::network::Client as Network;
use sap_interfaces::rpc::tcp_connection::Client as TcpConnection;
use sap_interfaces::rpc::tcp_listener::Client as TcpListener;
use sap_ring::as_bytes_mut;
use sap_rpc::{Caller, Connection, Error, Import, Kind, Object};
use sap_rt::{println, slots, sys};

use crate::Env;
use crate::channels::{Place, microseconds, time};
use crate::components::network_capnp::network_bootstrap;
use crate::ethernet::{self, Connected};
use crate::manager::Manager;
use crate::processes::{Component, Ended, To, start, stop, wait};
use crate::random::start_random;
use crate::store::is_refused;

/// The machine's address in QEMU's network, and the one where port 7 sends back what it gets.
const OWN: [u8; 4] = [10, 0, 2, 15];
const ECHO: [u8; 4] = [10, 0, 2, 100];
const ECHO_PORT: u16 = 7;
/// This computer's own, where nobody listens on port 1.
const HOST: [u8; 4] = [10, 0, 2, 2];
const NOBODY: u16 = 1;

/// How many bytes are written at once, and how often.
const PIECE: usize = 6000;
const PIECES: usize = 50;

/// The machine's Ethernet device is `connected` to something, if there is one.
pub fn check_network(info: &Env, connected: Connected) {
    let has_device = match connected {
        Connected::NoDevice => false,
        Connected::To(ethernet::QEMU) => true,
        // Nobody there sends back what it gets, or gives the machine an address, which
        // `network` would wait for.
        Connected::To(_) | Connected::ToNobody => {
            println!("missing device: QEMU's network, to check the program `network` on");
            return;
        }
    };
    let manager = Manager::start(info);
    // With a card and no random bytes, `network` doesn't run: whoever could guess the
    // numbers that its connections start from could take part in them.
    if has_device && manager.list(RANDOM_DEVICE).is_empty() {
        manager.stop();
        println!("missing device: a random device, which the network needs");
        return;
    }
    let (random_handle, random) = start_random(info, &manager);

    let (handle, network) = start_network(info, "", &[manager.devices, random]);

    let mut place = Place::new();
    if has_device {
        check_refused(&mut place, network);
        check_listener(&mut place, network);
        check_echo(info, &mut place, network);
        check_left(&mut place, network);
    } else {
        let mut few = [0; 64];
        let addresses = Network(Object::new(network)).addresses(&mut few, |_, _| ());
        assert!(is_refused(addresses.map(drop), Kind::Failed), "no network");
    }

    // A call that waits ends with the program.
    let (mut connection, object, words) = place.connect(network);
    if has_device {
        let listener = listen(&mut connection, &object, words, 80).expect("listen");
        let mut client = TcpListener(connection.object(&listener));
        let accepts = client.start_accept(words, |_, _| ()).expect("start");
        stop(handle);
        let ended = connection.wait(accepts, words).map(drop);
        assert_eq!(ended, Err(Error::Closed));
    } else {
        stop(handle);
    }
    drop(connection);
    place.end();

    assert_eq!(wait(handle), Ok(Ended::Stopped));
    if has_device {
        check_given_address(info, &[manager.devices, random]);
    }
    stop(random_handle);
    assert_eq!(wait(random_handle), Ok(Ended::Stopped));
    for (handle, served) in [(handle, network), (random_handle, random)] {
        let _ = slots::slot(served).delete();
        slots::free_range(handle, 2);
    }
    manager.stop();
    if !has_device {
        println!("missing device: an Ethernet device, to check the network on");
    }
}

/// Start `network` with the capabilities `passed`: to the devices, and to random bytes. It has
/// the address `address`, or asks for one if that is empty. Its handle, and its export.
fn start_network(info: &Env, address: &str, passed: &[usize]) -> (usize, usize) {
    let mut scratch = [0u64; 32];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<network_bootstrap::Builder>();
    root.set_endpoint(0);
    root.set_devices(1);
    root.set_random(2);
    root.set_log(3);
    root.set_address(address);
    let bootstrap = message.get_segments_for_output()[0].to_vec();
    let component = Component {
        routes: &[
            To::Serve,
            To::Passed(0),
            To::Passed(1),
            To::Client("log", "log"),
        ],
        exports: &["network"],
        takes_channels: true,
        // Less than all of the connections made here would take together.
        reservation: 3 << 20,
        limit: 3 << 20,
        ..Component::new("network", &info.network_hash, &bootstrap)
    };
    let started = start(info, &component, passed);
    started.expect("start network")
}

/// A machine that is told its address has that at once, and reaches others on its network.
fn check_given_address(info: &Env, passed: &[usize]) {
    let (handle, network) = start_network(info, "10.0.2.77/24", passed);
    let mut place = Place::new();
    let (mut channel, object, words) = place.connect(network);

    let addresses = Network(channel.object(&object)).addresses(words, |_, _| ());
    let addresses = addresses.expect("its addresses");
    let addresses = addresses.get().expect("its addresses").get_addresses();
    let addresses = addresses.expect("its addresses").iter();
    let own: Vec<&[u8]> = addresses.map(|own| own.expect("an address")).collect();
    assert_eq!(own, [[10, 0, 2, 77]], "only the one it was given");
    let connection = connect(&mut channel, &object, words, &ECHO, ECHO_PORT);
    // It ends with the channel.
    let _connection = connection.expect("connect from the address it was given");

    drop(channel);
    place.end();
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    let _ = slots::slot(network).delete();
    slots::free_range(handle, 2);
}

/// Connect to `port` of the machine with `address`.
fn connect(
    channel: &mut Connection<'_>,
    network: &Import,
    words: &mut [u64],
    address: &[u8],
    port: u16,
) -> Result<Import, Error> {
    let reply = Network(channel.object(network)).connect(words, |mut params, _| {
        params.set_address(address);
        params.set_port(port);
    })?;
    let connection = reply.get()?.connection_import(&reply.capabilities());
    Ok(connection.expect("a connection"))
}

fn listen(
    channel: &mut Connection<'_>,
    network: &Import,
    words: &mut [u64],
    port: u16,
) -> Result<Import, Error> {
    let reply =
        Network(channel.object(network)).listen(words, |mut params, _| params.set_port(port))?;
    let listener = reply.get()?.listener_import(&reply.capabilities());
    Ok(listener.expect("a listener"))
}

fn write(to: impl Caller, words: &mut [u64], data: &[u8]) -> Result<(), Error> {
    let written = TcpConnection(to).write(words, |mut params, _| params.set_data(data));
    written.map(drop)
}

fn read(from: impl Caller, words: &mut [u64]) -> Result<Vec<u8>, Error> {
    let reply = TcpConnection(from).read(words, |_, _| ())?;
    Ok(reply.get()?.get_data().expect("results").to_vec())
}

/// The machine's address, and calls on the network that must fail.
fn check_refused(place: &mut Place, network: usize) {
    // By the kernel, this waits for the address too.
    let mut few = [0; 64];
    let addresses = Network(Object::new(network)).addresses(&mut few, |_, _| ());
    let addresses = addresses.expect("the machine's addresses");
    let addresses = addresses.get().expect("results").get_addresses();
    let mut addresses = addresses.expect("a list").iter();
    let first = addresses.next().expect("one of them");
    assert_eq!(first.expect("an address"), OWN);
    assert!(addresses.next().is_none());

    let mut few = [0; 64];
    let connected = Network(Object::new(network)).connect(&mut few, |mut params, _| {
        params.set_address(&ECHO);
        params.set_port(ECHO_PORT);
    });
    let refused = is_refused(connected.map(drop), Kind::Failed);
    assert!(refused, "a connection without a channel");

    let (mut channel, object, words) = place.connect(network);
    let wrong: [(&str, &[u8], u16); 4] = [
        ("nobody listens", &HOST, NOBODY),
        ("no address", &[10, 0, 2], 80),
        ("the address of none", &[0; 4], 80),
        ("no port", &HOST, 0),
    ];
    for (what, address, port) in wrong {
        let connected = connect(&mut channel, &object, words, address, port);
        assert!(is_refused(connected, Kind::Failed), "{what}");
    }
    let name = Network(channel.object(&object)).resolve(words, |mut params, _| {
        params.set_name("not..a name");
    });
    assert!(is_refused(name.map(drop), Kind::Failed), "not a name");
}

/// A listener whom nobody connects to.
fn check_listener(place: &mut Place, network: usize) {
    let (mut channel, object, words) = place.connect(network);
    let first = listen(&mut channel, &object, words, 80).expect("listen");
    let second = listen(&mut channel, &object, words, 80);
    assert!(is_refused(second, Kind::Failed), "a port twice");
    let none = listen(&mut channel, &object, words, 0);
    assert!(is_refused(none, Kind::Failed), "port 0");

    let mut listener = TcpListener(channel.object(&first));
    let accepts = listener.start_accept(words, |_, _| ()).expect("start");
    let again = listener.accept(words, |_, _| ()).map(drop);
    assert!(is_refused(again, Kind::Failed), "two that wait");
    let mut listener = TcpListener(channel.object(&first));
    listener.close(words, |_, _| ()).map(drop).expect("close");
    let ended = channel.wait(accepts, words).map(drop);
    assert!(is_refused(ended, Kind::Failed), "it was closed");
    let gone = TcpListener(channel.object(&first)).accept(words, |_, _| ());
    assert!(is_refused(gone.map(drop), Kind::Failed), "it is closed");
    channel.release(first).expect("release");

    // The port can be had again, also when who has it goes.
    let _ = listen(&mut channel, &object, words, 80).expect("listen again");
    drop(channel);
    let (mut channel, object, words) = place.connect(network);
    let _ = listen(&mut channel, &object, words, 80).expect("listen after it");
}

/// What is written comes back, in order, and the end after it.
fn check_echo(info: &Env, place: &mut Place, network: usize) {
    let (mut channel, object, words) = place.connect(network);
    let echo = connect(&mut channel, &object, words, &ECHO, ECHO_PORT).expect("connect");

    let small = time(info, |_| {
        write(channel.object(&echo), words, b"a").expect("write");
        assert_eq!(read(channel.object(&echo), words), Ok(b"a".to_vec()));
    });

    let bytes = (0..PIECE * PIECES / 8).flat_map(|i| pattern(7, i).to_le_bytes());
    let all: Vec<u8> = bytes.collect();
    let mut found = Vec::new();
    let begin = sys::time();
    for (i, piece) in all.chunks(PIECE).enumerate() {
        write(channel.object(&echo), words, piece).expect("write");
        // Some are on their way all the time.
        while found.len() + 3 * PIECE < i * PIECE {
            found.extend(read(channel.object(&echo), words).expect("read"));
        }
    }
    let ended = TcpConnection(channel.object(&echo)).end_writes(words, |_, _| ());
    ended.map(drop).expect("end the writes");
    loop {
        let read = read(channel.object(&echo), words).expect("read");
        if read.is_empty() {
            break;
        }
        found.extend(read);
    }
    let elapsed = sys::time() - begin;
    assert!(found == all, "{} bytes of {}", found.len(), all.len());

    let more = write(channel.object(&echo), words, b"more");
    assert!(is_refused(more, Kind::Disconnected), "after the last");
    let again = read(channel.object(&echo), words);
    assert_eq!(again, Ok(Vec::new()), "the end stays");
    let rate = all.len() as u64 * info.timer_hz / elapsed.max(1) / 1000;
    println!(
        "TCP: what was written comes back, a byte after {}, and {rate} kB a second",
        microseconds(small)
    );
}

/// Connections that are closed, and that a client leaves behind, more than there is memory
/// for at once.
fn check_left(place: &mut Place, network: usize) {
    const CLIENTS: usize = 20;

    for _ in 0..CLIENTS {
        let (mut channel, object, words) = place.connect(network);
        let mut connect = || connect(&mut channel, &object, words, &ECHO, ECHO_PORT);
        let [closed, reads, _left] =
            [connect(), connect(), connect()].map(|made| made.expect("connect"));

        write(channel.object(&closed), words, b"last").expect("write");
        let mut client = TcpConnection(channel.object(&closed));
        client.close(words, |_, _| ()).map(drop).expect("close");
        let gone = write(channel.object(&closed), words, b"more");
        assert!(is_refused(gone, Kind::Failed), "it is closed");
        // This one waits when its client goes.
        let mut client = TcpConnection(channel.object(&reads));
        let _ = client.start_read(words, |_, _| ()).expect("start");
    }
    println!("connections are gone with the client that made them, and their memory with them");
}
