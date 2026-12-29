//! The drivers of Ethernet devices (`user/programs/virtio-ethernet` and others), on the
//! machine's first one: frames both ways, calls that must fail, a client that goes while it waits for
//! frames, and a driver that ends.
//!
//! What answers is another machine on the network, which is asked for its Ethernet address
//! (ARP): the router in the network that QEMU makes up, or the computer that a board has its
//! cable to (`NETWORKS`).

use alloc::vec;

use sap_interfaces::rpc::devices;
use sap_interfaces::rpc::ethernet_device::Client;
use sap_process::process_slot;
use sap_rpc::{Caller, Error, Kind, Object, Start, Window};
use sap_rt::slots::OwnedSlot;
use sap_rt::{println, sys};

use crate::Env;
use crate::channels::{Place, microseconds, time};
use crate::manager::Manager;
use crate::store::is_refused;

/// A network that the machine may be on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    /// The machine's own address there, and that of one that answers.
    own: [u8; 4],
    other: [u8; 4],
}

/// The one that QEMU makes up, with a router.
pub const QEMU: Network = Network {
    own: [10, 0, 2, 15],
    other: [10, 0, 2, 2],
};

/// A cable from a board to the computer it is started from (`tools/board/dongshanpi/run.py`).
const CABLE: Network = Network {
    own: [10, 77, 0, 2],
    other: [10, 77, 0, 1],
};

const NETWORKS: [Network; 2] = [QEMU, CABLE];

/// How many seconds they have to answer. A cable may take some until it has agreed on a speed.
const PATIENCE: u64 = 5;

/// The kind of frame that ARP uses, and what a message is.
const ARP: [u8; 2] = [0x08, 0x06];
const REQUEST: u8 = 1;
const REPLY: u8 = 2;

/// The longest frame, and how many arrive at most while nobody asks for them.
const LONGEST: usize = 1514;
const KEPT: usize = 8;

/// What the machine's first Ethernet device is connected to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connected {
    /// There is no such device.
    NoDevice,
    /// None of `NETWORKS`: nobody answers, though there may be a cable.
    ToNobody,
    To(Network),
}

/// Returns what the device that was checked is connected to.
pub fn check_ethernet(info: &Env) -> Connected {
    let manager = Manager::start(info);
    let Some(device) = device(&manager) else {
        manager.stop();
        println!("missing device: an Ethernet device");
        return Connected::NoDevice;
    };
    let device = device.number();

    let mut place = Place::new();
    let (mut connection, object, words) = place.connect(device);
    let own = address(connection.object(&object), words);
    connection.set_deadline(Some(sys::time() + PATIENCE * info.timer_hz));
    let network = network(&mut Client(connection.object(&object)), words, own);
    let Some(network) = network else {
        drop(connection);
        place.end();
        manager.stop();
        println!("missing device: another machine on the network");
        return Connected::ToNobody;
    };
    connection.set_deadline(None);
    let mut client = Client(connection.object(&object));
    let asks = request(own, network);

    // One frame at a time, and then as many as the driver keeps.
    let each = time(info, |_| {
        assert_eq!(send(&mut client, words, &[&asks]), Ok(1));
        assert_eq!(replies(&mut client, words, own, network), 1);
    });
    assert_eq!(send(&mut client, words, &[&asks[..]; 3]), Ok(3));
    let mut arrived = 0;
    while arrived < 3 {
        arrived += replies(&mut client, words, own, network);
    }

    for wrong in [0, LONGEST + 1] {
        let refused = send(&mut client, words, &[&asks, &vec![0; wrong]]);
        assert!(is_refused(refused, Kind::Failed), "{wrong} bytes");
    }
    let mut few = [0; 120];
    let by_kernel = Client(Object::new(device)).receive(&mut few, |_, _| ());
    let refused = is_refused(by_kernel.map(drop), Kind::Failed);
    assert!(refused, "frames don't fit the kernel's messages");

    // A second call that waits is refused, and the first goes on.
    let first = client.start_receive(words, |_, _| ()).expect("start");
    let second = client.start_receive(words, |_, _| ()).expect("start");
    let second = connection.wait(second, words).map(drop);
    assert!(is_refused(second, Kind::Failed), "two that wait");
    let mut client = Client(connection.object(&object));
    assert_eq!(send(&mut client, words, &[&asks]), Ok(1));
    let received = connection.wait(first, words).map(drop);
    assert_eq!(received, Ok(()));

    // One whose client goes leaves the next in peace. Frames that nobody asks for don't stop
    // the device either.
    let mut client = Client(connection.object(&object));
    let _ = client.start_receive(words, |_, _| ()).expect("start");
    drop(connection);
    let (mut connection, object, words) = place.connect(device);
    let mut client = Client(connection.object(&object));
    for _ in 0..3 * KEPT {
        assert!(send(&mut client, words, &[&asks]).is_ok());
    }
    let mut arrived = 0;
    while arrived == 0 {
        arrived = replies(&mut client, words, own, network);
    }

    // A call that waits ends with the driver, if no frame came just before.
    let waits = client.start_receive(words, |_, _| ()).expect("start");
    manager.stop();
    let ended = connection.wait(waits, words).map(drop);
    assert!(matches!(ended, Ok(()) | Err(Error::Closed)), "{ended:?}");
    let mut client = Client(connection.object(&object));
    assert!(send(&mut client, words, &[&asks]).is_err(), "it is gone");
    drop(connection);
    place.end();

    println!(
        "Ethernet frames go out and arrive, {} for one each way",
        microseconds(each)
    );
    Connected::To(network)
}

/// Which of `NETWORKS` the device with address `own` is on, asking on each. None
/// if nobody answered before the deadline of the calls on `device`.
fn network(
    device: &mut Client<impl Caller + Start>,
    words: &mut [u64],
    own: [u8; 6],
) -> Option<Network> {
    for network in NETWORKS {
        let sent = send(device, words, &[&request(own, network)]);
        assert_eq!(sent, Ok(1));
    }
    loop {
        let received = match device.receive(words, |_, _| ()) {
            Err(Error::TimedOut) => return None,
            received => received.expect("receive"),
        };
        let frames = received.get().expect("results").get_frames();
        let mut frames = frames.expect("a list").iter();
        let network = frames.find_map(|frame| {
            let frame = frame.expect("a frame");
            let is_of = |network: &&Network| is_reply(frame, own, **network);
            NETWORKS.iter().find(is_of).copied()
        });
        if network.is_some() {
            return network;
        }
    }
}

/// The first Ethernet device of `manager`'s, if there is one.
fn device(manager: &Manager) -> Option<OwnedSlot> {
    if manager.ethernet_devices() == 0 {
        return None;
    }
    let arrives = OwnedSlot::empty().expect("a slot");
    let mut devices = devices::Client(Object {
        capability: manager.devices,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let mut words = [0; 64];
    let reply = devices.ethernet_device(&mut words, |_, _| ());
    let reply = reply.expect("the first Ethernet device");
    let device = reply.get().expect("results");
    let device = device.device_slot(&reply.capabilities());
    Some(device.and_then(OwnedSlot::take).expect("a device"))
}

/// The device's own address.
fn address(device: impl Caller, words: &mut [u64]) -> [u8; 6] {
    let info = Client(device).info(words, |_, _| ()).expect("info");
    let info = info.get().expect("results");
    assert_eq!(info.get_longest() as usize, LONGEST);
    let address = info.get_address().expect("an address").try_into();
    let address: [u8; 6] = address.expect("6 bytes");
    assert!(address != [0; 6] && address[0] & 1 == 0, "one machine's");
    address
}

/// The frame in which the machine with Ethernet address `own` asks for that of the other one
/// on `network`.
fn request(own: [u8; 6], network: Network) -> [u8; 42] {
    // Ethernet addresses, 6 bytes long, for those of IPv4, 4 bytes.
    const KIND: [u8; 6] = [0, 1, 0x08, 0, 6, 4];

    let mut frame = [0; 42];
    let parts = [
        &[0xff; 6][..],
        &own,
        &ARP,
        &KIND,
        &[0, REQUEST],
        &own,
        &network.own,
        &[0; 6],
        &network.other,
    ];
    let mut at = 0;
    for part in parts {
        frame[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    }
    assert_eq!(at, frame.len());
    frame
}

/// Send `frames`: how many the device took.
fn send(
    device: &mut Client<impl Caller>,
    words: &mut [u64],
    frames: &[&[u8]],
) -> Result<u32, Error> {
    let sent = device.send(words, |params, _| {
        let mut list = params.init_frames(frames.len() as u32);
        for (i, frame) in frames.iter().enumerate() {
            list.set(i as u32, frame);
        }
    })?;
    Ok(sent.get()?.get_taken())
}

/// Whether `frame` answers `request`.
fn is_reply(frame: &[u8], own: [u8; 6], network: Network) -> bool {
    frame.len() >= 42
        && frame[..6] == own
        && frame[12..14] == ARP
        && frame[21] == REPLY
        && frame[28..32] == network.other
}

/// Receive frames until there are some that answer `request` among them: how many of those.
fn replies(
    device: &mut Client<impl Caller + Start>,
    words: &mut [u64],
    own: [u8; 6],
    network: Network,
) -> usize {
    loop {
        let received = device.receive(words, |_, _| ()).expect("receive");
        let frames = received.get().expect("results").get_frames();
        let frames = frames.expect("a list");
        assert!(!frames.is_empty() && frames.len() as usize <= KEPT);
        let frames = frames.iter().map(|frame| frame.expect("a frame"));
        let count = frames.filter(|frame| is_reply(frame, own, network)).count();
        if count > 0 {
            return count;
        }
    }
}
