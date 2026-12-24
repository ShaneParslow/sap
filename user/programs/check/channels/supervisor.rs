//! Channels to the supervisor, which makes them and is the server of its own interfaces,
//! too (`supervisor/channels.rs`).

use alloc::vec;

use sap_interfaces::rpc::{instance, supervisor};
use sap_interfaces::supervisor_capnp::end;
use sap_process::process_slot;
use sap_rpc::{Give, Window};
use sap_rt::{account, println, slots};

use super::{wait_until_used, with_channel};
use crate::Env;
use crate::processes::{
    Component, Ended, Mode, To, bad_component, peer_bootstrap, refused, start, stop, wait,
};

/// Start components, stop them and wait for them on one.
pub fn check_supervisor_channel(info: &Env) {
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    start_long(info);
    use_handle(info);
    wait_until_used(info, before);
    println!(
        "the supervisor takes channels, so a component's description may be longer than a call \
         through the kernel"
    );
}

/// Descriptions longer than a call through the kernel, up to nearly what one on a
/// channel takes.
fn start_long(info: &Env) {
    let (bootstrap, len) = peer_bootstrap(Mode::Exit(6), 0);
    for skip in [100u16, 200, 900] {
        // The code to exit with is behind as many zeros, which the root pointer skips:
        // how many is from its bit 2 on.
        let skipped = usize::from(skip) * 8;
        let mut long = vec![0; skipped + len];
        long[..8].copy_from_slice(&bootstrap[..8]);
        long[..2].copy_from_slice(&(skip << 2).to_le_bytes());
        long[skipped + 8..].copy_from_slice(&bootstrap[8..len]);

        let component = Component::new("long", &info.peer_hash, &long);
        let (handle, _) = start(info, &component, &[]).expect("start");
        assert_eq!(wait(handle), Ok(Ended::Exited(6)), "{skip} words more");
        slots::free(handle);
    }
}

/// The handle to an instance, on a channel that another capability to the supervisor
/// opened.
fn use_handle(info: &Env) {
    let (bootstrap, len) = peer_bootstrap(Mode::Restartable, 0);
    let runs = Component {
        routes: &[To::Serve],
        exports: &["service"],
        ..Component::new("runs", &info.peer_hash, &bootstrap[..len])
    };
    let (handle, _) = start(info, &runs, &[]).expect("start");

    with_channel(info.supervisor, Window::NONE, |connection, own, words| {
        let nothing = supervisor::Client(connection.object(own)).start(words, |_, _| ());
        let nothing = refused(nothing.map(drop));
        assert_eq!(nothing, Err(bad_component()), "no component");

        // What isn't an object of the supervisor's.
        let parent = connection.adopt(Give::copy(process_slot::PARENT), words);
        if let Ok(parent) = parent {
            let called = supervisor::Client(connection.object(&parent)).start(words, |_, _| ());
            assert!(refused(called.map(drop)).is_err(), "the parent capability");
        }

        let on_handle = connection.adopt(Give::copy(handle), words);
        let on_handle = on_handle.expect("adopt the handle");
        let mut client = instance::Client(connection.object(&on_handle));
        let started = client.start_wait(words, |_, _| ()).expect("start waiting");
        let waited = refused(connection.wait(started, words).map(drop));
        assert!(waited.is_err(), "nobody waits for that answer");

        // Once stopped, it has ended, so waiting is answered at once.
        let mut client = instance::Client(connection.object(&on_handle));
        client.stop(words, |_, _| ()).expect("stop");
        let ended = client.wait(words, |_, _| ()).expect("wait");
        let end = ended.get().expect("the results").get_end();
        let end = end.expect("how it ended").which();
        assert!(matches!(end, Ok(end::Stopped(()))));
        drop(ended);

        // It was waited for, and is gone.
        let mut client = instance::Client(connection.object(&on_handle));
        let again = refused(client.stop(words, |_, _| ()).map(drop));
        assert!(again.is_err(), "a handle that stopped working");
    });
    assert!(slots::slot(handle).identify().is_err());
    slots::free_range(handle, 2);

    // By the kernel all is as before.
    let (handle, _) = start(info, &runs, &[]).expect("start");
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 2);
}
