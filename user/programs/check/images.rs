//! Programs whose images the loader doesn't have: it reads them from a `Blob`
//! (`interfaces/system/blob.capnp`), here one of the store's, and starts what has the
//! hash that was asked for, whoever it came from.

use alloc::vec::Vec;

use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::supervisor_capnp::OnEnd;
use sap_rt::{account, println, slots, sys};

use crate::Env;
use crate::catalogs::check_catalogs;
use crate::channels::wait_until_used;
use crate::installed::{check_installed, check_uses};
use crate::processes::{Component, Ended, Mode, PEER, To, count, crash, peer_bootstrap};
use crate::processes::{start, stop, time_to_start, wait, yield_for};
use crate::store::Client;

/// Where the image comes from in all of these: the first capability passed.
const SOURCE: Option<To> = Some(To::Passed(0));

/// An image in the store that the loader doesn't have.
struct Stored {
    blob: usize,
    hash: [u8; 32],
}

pub fn check_images(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let client = Client::new();
    let (storage, control) = client.child(info.store, 3 << 20).expect("an account");

    // The peer, with a byte more, which changes nothing but the hash.
    let mut image: Vec<u8> = PEER.into();
    image.push(0);
    let blob = client.make_blob(&storage, &image);
    let stored = Stored {
        blob: blob.number(),
        hash: *blake3::hash(&image).as_bytes(),
    };

    let before = used();
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(7), 0);
    let exits = Component {
        image: SOURCE,
        ..Component::new("stored", &stored.hash, &bootstrap[..len])
    };
    let from_boot = Component {
        image_hash: &info.peer_hash,
        image: None,
        ..exits
    };
    let both = [(exits, &[stored.blob][..]), (from_boot, &[])];
    let [from_store, from_boot] = both.map(|(component, passed)| {
        let begun = sys::time();
        let (handle, _) = start(info, &component, passed).expect("start");
        assert_eq!(wait(handle), Ok(Ended::Exited(7)), "it runs");
        slots::free(handle);
        (sys::time() - begun) * 1000 / info.timer_hz
    });
    let unknown = Component {
        image: None,
        ..exits
    };
    let without = StartFailure::NoSuchImage;
    assert_eq!(ended(info, &unknown, &[]), Ended::NotStarted(without));
    wait_until_used(info, before);

    check_bad_sources(info, &client, storage.number(), &stored, &exits);
    wait_until_used(info, before);
    check_silent_sources(info, &stored, &exits);
    wait_until_used(info, before);
    check_stops(info, &stored);
    wait_until_used(info, before);
    check_catalogs(info, stored.blob, &stored.hash);
    wait_until_used(info, before);
    check_installed(info, &image, &stored.hash);
    wait_until_used(info, before);
    check_uses(info, &image, &stored.hash);

    client.end(&control).expect("end");
    println!(
        "a program from the store runs, and again after it failed, if it has the hash that was \
         asked for; sources that aren't, end or never answer cost only those who name them; from \
         start to end it takes {from_store} ms, and {from_boot} ms with an image that came with \
         the boot"
    );
}

/// How `component`, which is passed `passed`, ends.
fn ended(info: &Env, component: &Component, passed: &[usize]) -> Ended {
    let (handle, _) = start(info, component, passed).expect("start");
    let ended = wait(handle).expect("its end");
    slots::free(handle);
    ended
}

/// Sources of something else than the program, or of nothing.
fn check_bad_sources(
    info: &Env,
    client: &Client,
    storage: usize,
    stored: &Stored,
    exits: &Component,
) {
    let bad = Ended::NotStarted(StartFailure::BadSource);
    let other = Component {
        image_hash: &info.peer_hash,
        ..*exits
    };
    let given = ended(info, &other, &[stored.blob]);
    assert_eq!(given, bad, "an image with another hash");

    // The store takes channels, but these aren't blobs; and this isn't to a server.
    let holder = client.create(storage).expect("a ref");
    for source in [holder.number(), info.log, info.asid_pool] {
        assert_eq!(ended(info, exits, &[source]), bad, "no blob");
    }

    let empty = client.make_blob(storage, &[]);
    let hash = blake3::hash(&[]);
    let nothing = Component {
        image_hash: hash.as_bytes(),
        ..*exits
    };
    let given = ended(info, &nothing, &[empty.number()]);
    let why = StartFailure::BadProgram;
    assert_eq!(given, Ended::NotStarted(why), "an empty image");

    // Its account has to have room for the image.
    for limit in [64 << 10, 256 << 10] {
        let small = Component {
            reservation: 0,
            limit,
            ..*exits
        };
        let given = ended(info, &small, &[stored.blob]);
        let why = StartFailure::TooLittleMemory;
        assert_eq!(given, Ended::NotStarted(why), "in {limit} bytes");
    }
}

/// Sources that never answer: more of them than the loader has threads at first. Others
/// start meanwhile, and those that wait can be stopped, or fail once their source ends.
fn check_silent_sources(info: &Env, stored: &Stored, exits: &Component) {
    const WAITING: [&str; 5] = ["waits0", "waits1", "waits2", "waits3", "waits4"];
    let (bootstrap, len) = peer_bootstrap(Mode::KeepChannels, 0);
    let silent = Component {
        routes: &[To::Serve],
        exports: &["blob"],
        takes_channels: true,
        ..Component::new("silent", &info.peer_hash, &bootstrap[..len])
    };
    let (server, source) = start(info, &silent, &[]).expect("start");
    let waiting = WAITING.map(|name| {
        let waits = Component {
            name,
            reservation: 0,
            ..*exits
        };
        let (handle, _) = start(info, &waits, &[source]).expect("start");
        handle
    });

    for (image_hash, image, passed) in [
        (&info.peer_hash, None, &[][..]),
        (&stored.hash, SOURCE, &[stored.blob]),
    ] {
        let runs = Component {
            image_hash,
            image,
            ..*exits
        };
        assert_eq!(ended(info, &runs, passed), Ended::Exited(7), "meanwhile");
    }

    let (stopped, left) = waiting.split_at(3);
    for &handle in stopped {
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped), "while it waits");
    }
    stop(server);
    assert_eq!(wait(server), Ok(Ended::Stopped));
    for &handle in left {
        let why = StartFailure::BadSource;
        assert_eq!(wait(handle), Ok(Ended::NotStarted(why)), "its source ended");
    }

    slots::free_range(server, 2);
    for handle in waiting {
        slots::free(handle);
    }
}

/// One that fails is started again from the store. One stopped at any moment gives all
/// back that it was loaded with.
fn check_stops(info: &Env, stored: &Stored) {
    let (bootstrap, len) = peer_bootstrap(Mode::Restartable, 0);
    let serves = Component {
        routes: &[To::Serve],
        image: SOURCE,
        exports: &["service"],
        on_end: OnEnd::Restart,
        reservation: 0,
        ..Component::new("serves", &stored.hash, &bootstrap[..len])
    };
    let (handle, service) = start(info, &serves, &[stored.blob]).expect("start");
    assert_eq!((count(service), count(service)), (Ok(1), Ok(2)));
    assert!(crash(service).is_err(), "it answers nothing");
    assert_eq!(count(service), Ok(1), "it runs again");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);

    let took = time_to_start(info, &serves, &[stored.blob]);
    for turn in 0..60 {
        let (handle, _) = start(info, &serves, &[stored.blob]).expect("start");
        yield_for(took * turn / 45);
        stop(handle);
        assert_eq!(wait(handle), Ok(Ended::Stopped), "stopped early");
        slots::free_range(handle, 2);
    }
}
