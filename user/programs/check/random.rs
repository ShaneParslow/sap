//! Random bytes (`interfaces/system/random.capnp`): from the machine's random device, by
//! its driver, and from the program `random`, which makes more of them.

use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::rpc::{devices, random};
use sap_ring::as_bytes_mut;
use sap_rpc::{Error, Kind, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::OwnedSlot;
use sap_rt::{println, slots};

use crate::Env;
use crate::components::random_capnp::random_bootstrap;
use crate::disk::Manager;
use crate::processes::{Component, Ended, To, start, stop, wait};
use crate::store::is_refused;

/// `count` bytes of `source`'s.
fn bytes(source: usize, count: u32) -> Result<Vec<u8>, Error> {
    let mut words = [0; MAX_MESSAGE_LENGTH];
    let mut source = random::Client(Object::new(source));
    let reply = source.bytes(&mut words, |mut params, _| params.set_count(count))?;
    Ok(reply.get()?.get_data().expect("results").to_vec())
}

/// That `source` gives what it is asked for, never the same twice, and nothing that looks
/// as if it weren't random at all.
fn check_source(source: usize) {
    assert_eq!(bytes(source, 0).expect("no bytes").len(), 0);
    let mut all = Vec::new();
    for count in [32, 1, 700, 32] {
        let given = bytes(source, count).expect("random bytes");
        assert_eq!(given.len(), count as usize);
        all.extend(given);
    }
    assert_ne!(all[..32], all[733..], "two keys");
    let mut counts = [0; 256];
    all.iter().for_each(|&byte| counts[usize::from(byte)] += 1);
    // About 3 of each.
    assert!(counts.iter().all(|&count| count < 30), "{counts:?}");

    for count in [2000, u32::MAX] {
        let more = bytes(source, count);
        assert!(is_refused(more, Kind::Failed), "more than an answer has");
    }
}

/// The program `random`, with the devices of `manager`: its handle, and what it serves.
pub fn start_random(info: &Env, manager: &Manager) -> (usize, usize) {
    let mut scratch = [0u64; 32];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut root = message.init_root::<random_bootstrap::Builder>();
    root.set_endpoint(0);
    root.set_devices(1);
    root.set_log(2);
    let bootstrap = message.get_segments_for_output()[0].to_vec();
    let component = Component {
        routes: &[To::Serve, To::Passed(0), To::Client("log", "log")],
        exports: &["random"],
        ..Component::new("random", &info.random_hash, &bootstrap)
    };
    start(info, &component, &[manager.devices]).expect("start random")
}

pub fn check_random(info: &Env) {
    let manager = Manager::start(info);
    let device = device(&manager);
    if let Some(device) = &device {
        check_source(device.number());
    }

    let (handle, source) = start_random(info, &manager);
    if device.is_some() {
        check_source(source);
    } else {
        let none = bytes(source, 1);
        assert!(is_refused(none, Kind::Failed), "nothing to take any from");
    }

    // What it has it can go on with.
    drop(device);
    let has_device = bytes(source, 1).is_ok();
    manager.stop();
    assert_eq!(bytes(source, 32).is_ok(), has_device);
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    let _ = slots::slot(source).delete();
    slots::free_range(handle, 2);

    if has_device {
        println!("random bytes come from the machine's device, and never twice");
    } else {
        println!("no random device, and so no random bytes");
    }
}

/// The first random device of `manager`'s, if there is one.
fn device(manager: &Manager) -> Option<OwnedSlot> {
    let arrives = OwnedSlot::empty().expect("a slot");
    let mut devices = devices::Client(Object {
        capability: manager.devices,
        window: Window {
            space: sap_process::process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let mut words = [0; 64];
    let count = devices.random_devices(&mut words, |_, _| ());
    let count = count.expect("how many random devices");
    if count.get().expect("results").get_count() == 0 {
        return None;
    }
    let reply = devices.random_device(&mut words, |_, _| ());
    let reply = reply.expect("the first random device");
    let device = reply.get().expect("results");
    let device = device.device_slot(&reply.capabilities());
    Some(device.and_then(OwnedSlot::take).expect("a device"))
}
