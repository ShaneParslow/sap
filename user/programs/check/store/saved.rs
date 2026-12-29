//! A store on a disk: started again, it has what it had when it was last saved, as
//! it was at one moment, whenever it was stopped.
//!
//! Only on a disk that is blank, which it is again afterwards.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::block_capnp::block_device;
use sap_interfaces::rpc::storage_account;
use sap_ring::as_bytes_mut;
use sap_rpc::{Error, Kind, Window};
use sap_rt::slots::OwnedSlot;
use sap_rt::{println, slots};

use super::blob::some_bytes;
use super::{Client, LONGEST, SAMPLE, is_refused};
use crate::Env;
use crate::channels::{microseconds, settled_use, time, wait_until_used, with_channel};
use crate::components::store_capnp::store_bootstrap;
use crate::disk::{fill, is_filled};
use crate::manager::Manager;
use crate::processes::{Component, Ended, To, finish, start, stop, wait, yield_for};

/// The limits of the store, and of an account in it.
const TOP_LIMIT: u64 = 4 << 20;
const LIMIT: u64 = 1 << 20;

/// What a store needs to run, and not much more.
const SMALL: u64 = 5 << 19;

/// How many refs, with texts that together take many blocks of the disk.
const MANY: u64 = 400;

/// The size of a blob with several pieces.
const BLOB: usize = 100_000;

/// How often the store is stopped while it saves.
const STOPS: u64 = 16;

/// A store that runs, on the disk of the device manager it was started with: its
/// handle, and its two top accounts.
struct Store {
    handle: usize,
    top: usize,
    temporary: usize,
}

impl Store {
    /// Start one, which makes a volume if it may. Whether it runs shows at the
    /// first call.
    fn start(info: &Env, manager: &Manager, may_make: bool) -> Self {
        Store::start_with(info, manager, may_make, 8 << 20)
    }

    /// The same, with `memory` bytes.
    fn start_with(info: &Env, manager: &Manager, may_make: bool, memory: u64) -> Self {
        let mut scratch = [0u64; 16];
        let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
        let mut message = Builder::new(&mut allocator);
        let mut bootstrap = message.init_root::<store_bootstrap::Builder>();
        bootstrap.set_endpoint(0);
        bootstrap.set_limit(TOP_LIMIT);
        bootstrap.set_log(1);
        bootstrap.set_devices(2);
        bootstrap.set_make_volume(may_make);
        let bootstrap = message.get_segments_for_output()[0].to_vec();

        let component = Component {
            routes: &[To::Serve, To::Client("log", "log"), To::Passed(0)],
            exports: &["lasting", "temporary"],
            takes_channels: true,
            finishes: true,
            reservation: memory,
            stack_pages: 16,
            ..Component::new("saved-store", &info.store_hash, &bootstrap)
        };
        let started = start(info, &component, &[manager.devices]);
        let (handle, top) = started.expect("start a store");
        Store {
            handle,
            top,
            temporary: top + 1,
        }
    }

    /// End it, whatever it is doing.
    fn stop(self) {
        stop(self.handle);
        self.forget(Ended::Stopped);
    }

    /// Have it end in good order.
    fn finish(self) {
        finish(self.handle);
        self.forget(Ended::Exited(0));
    }

    /// Check that it ended by itself, for want of a disk it may use.
    fn refuses(self, client: &Client) {
        assert!(client.used(self.top).is_err(), "a store on this disk");
        self.forget(Ended::Exited(1));
    }

    /// Check how it ended.
    fn forget(self, how: Ended) {
        assert_eq!(wait(self.handle), Ok(how));
        for export in [self.top, self.temporary] {
            let _ = slots::slot(export).delete();
        }
        slots::free_range(self.handle, 3);
    }
}

pub fn check_saved(info: &Env) {
    let slots_before = slots::in_use();
    let manager = Manager::start(info);
    if manager.list(block_device::TYPE_ID).is_empty() {
        manager.stop();
        println!("missing device: a disk, to check a store on");
        return;
    }

    if !is_filled(&manager, 0) {
        manager.stop();
        println!("something on the disk: a store on it not checked");
        return;
    }

    let client = Client::new();
    Store::start(info, &manager, false).refuses(&client);
    let store = Store::start(info, &manager, true);
    let unused = client.used(store.top).expect("a store on a new volume");
    assert_eq!(client.save(info.store), Ok(false), "a store in memory");
    store.stop();

    check_kept(info, &client, &manager);
    let took = measure(info, &client, &manager);
    let done = check_stopped(info, &client, &manager, took);
    check_by_itself(info, &client, &manager);
    check_apart(info, &client, &manager);
    check_full(info, &client, &manager);
    check_many(info, &client, &manager, unused);
    check_failing_disk(info, &client, manager);

    // Now it isn't blank, and it isn't a store's.
    let manager = Manager::start(info);
    fill(&manager, 1);
    Store::start(info, &manager, true).refuses(&client);
    assert!(is_filled(&manager, 1), "a disk with something else on it");
    fill(&manager, 0);
    Store::start(info, &manager, false).refuses(&client);
    manager.stop();
    drop(client);
    assert_eq!(slots::in_use(), slots_before, "every slot is given back");
    println!(
        "a store on a disk has what was saved when it starts again, and nothing temporary, also \
         after {STOPS} stops about when it saved, {done} of them later than that; saving a \
         change takes {}",
        microseconds(took)
    );
}

/// Values, refs and accounts, with the capabilities between them, are the same
/// after a restart, and so is what they use.
fn check_kept(info: &Env, client: &Client, manager: &Manager) {
    let store = Store::start(info, manager, false);
    let root = client.root(store.top).expect("root");
    let (account, control) = client.child(store.top, LIMIT).expect("an account");
    let inner = client.root(&account).expect("its root");
    let text: String = ('a'..='z').cycle().take(700).collect();
    let (written, inner_hash) = client.write(&inner, &[], 7, &text, &[]).expect("write");
    assert!(written);

    // A blob, in a value of its own.
    let blob = client.make_blob(store.top, &some_bytes(BLOB));
    let holder = client.create(store.top).expect("a ref");
    client.set(&holder, 3, &[blob.number()]);

    let never_written = client.create(store.top).expect("a ref");
    let gone = client.create(&account).expect("a ref that will be gone");
    let read_only = client.read_only(&inner).expect("read only");
    let links = [
        &account,
        &control,
        &read_only,
        &never_written,
        &gone,
        &root,
        &holder,
    ];
    let links = links.map(|link| link.number());
    let hash = client.set(&root, 1, &links);
    client.collect(&account).expect("collect");

    // What is temporary isn't, though it is saved in the middle of it.
    let unused = client.used(store.temporary).expect("usage");
    let scratch = client.root(store.temporary).expect("its root");
    client.set(&scratch, 2, &[inner.number()]);
    client.create(store.temporary).expect("a temporary ref");
    assert_eq!(client.save(store.temporary), Ok(false), "nothing to save");
    let usage = [client.usage(store.top), client.usage(&account)];
    // Nor is a blob that isn't finished, or what it costs.
    let unfinished = client.create_blob(store.top, BLOB as u64);
    let unfinished = unfinished.expect("a blob to write");
    client.write_blob(&unfinished, b"half").expect("write");
    let (_, limit) = usage[0].expect("usage");
    assert!(
        limit <= TOP_LIMIT,
        "it is as set, or what the disk has room for"
    );
    assert_eq!(client.save(store.top), Ok(true));
    store.stop();
    assert!(client.used(&account).is_err(), "a store that ended");

    let store = Store::start(info, manager, false);
    let found = client
        .read(&client.root(store.top).expect("root"))
        .expect("read");
    assert_eq!((found.number, &found.hash), (1, &hash));
    let account = found.link(0);
    assert_eq!([client.usage(store.top), client.usage(account)], usage);
    assert_eq!(client.used(store.temporary), Ok(unused), "a new one");
    let scratch = client.root(store.temporary).expect("its root");
    assert_eq!(client.read(&scratch).expect("read").hash, []);

    let inner = client
        .read(&client.root(account).expect("root"))
        .expect("read");
    assert_eq!((inner.number, &inner.text), (7, &text));
    assert_eq!((inner.type_id, inner.hash), (SAMPLE, inner_hash.clone()));
    let read_only = client
        .read(found.link(2))
        .expect("read what is only for that");
    assert_eq!(read_only.hash, inner_hash);
    let refused = client.write(found.link(2), &inner_hash, 8, "", &[]);
    assert!(
        is_refused(refused, Kind::Failed),
        "it is still only for reading"
    );
    assert_eq!(
        client.read(found.link(3)).expect("read").hash,
        [],
        "never written"
    );
    assert!(found.links[4].is_none(), "what was gone isn't there again");
    let itself = client.read(found.link(5)).expect("read").hash;
    assert_eq!(itself, hash);

    let holder = client.read(found.link(6)).expect("read");
    client.check_blob(holder.link(0), &some_bytes(BLOB));

    // Ended for good, too; and the root as at first, but for its value.
    client.end(found.link(1)).expect("end the account");
    client.set(&client.root(store.top).expect("root"), 0, &[]);
    client.collect(store.top).expect("collect");
    client.save(store.top).expect("save");
    let used = client.used(store.top);
    store.stop();
    let store = Store::start(info, manager, false);
    assert_eq!(client.used(store.top), used);
    store.stop();
}

/// How long it takes to save one change, in tenths of a microsecond.
fn measure(info: &Env, client: &Client, manager: &Manager) -> u64 {
    let store = Store::start(info, manager, false);
    let root = client.root(store.top).expect("root");
    let took = time(info, |number| {
        client.set(&root, number, &[]);
        client.save(store.top).expect("save");
    });
    store.stop();
    took
}

/// Stopped at any time while it saves, the store has all that was written up to
/// some moment, and nothing after it. Returns how often it had saved everything:
/// it is stopped after anything from no time to a bit more than the time saving
/// takes, `took`.
fn check_stopped(info: &Env, client: &Client, manager: &Manager, took: u64) -> u64 {
    let store = Store::start(info, manager, false);
    let root = client.root(store.top).expect("root");
    let [first, second] = [0; 2].map(|_| client.create(store.top).expect("a ref"));
    client.set(&first, 0, &[]);
    client.set(&second, 0, &[]);
    client.set(&root, 0, &[first.number(), second.number()]);
    client.save(store.top).expect("save");
    store.stop();

    // With a store that did nothing, so that what check itself needs is there.
    let store = Store::start(info, manager, false);
    client.used(store.top).expect("usage");
    store.stop();
    let used = settled_use(info);

    let mut saved = 0;
    let mut done = 0;
    for round in 1..=STOPS {
        let store = Store::start(info, manager, false);
        let found = client
            .read(&client.root(store.top).expect("root"))
            .expect("read");
        let numbers = [0, 1].map(|link| client.read(found.link(link)).expect("read").number);
        assert!(
            numbers[0] == numbers[1] || numbers[0] == numbers[1] + 1,
            "{numbers:?}: a later write without an earlier one"
        );
        done += u64::from(round > 1 && numbers[0] == (round - 1) * 10);
        assert!((saved..=round * 10).contains(&numbers[1]), "{numbers:?}");

        for number in round * 10 - 3..round * 10 {
            for link in [0, 1] {
                let hash = client.read(found.link(link)).expect("read").hash;
                let text = "some text to write";
                let written = client.write(found.link(link), &hash, number, text, &[]);
                assert!(written.expect("write").0);
            }
        }
        client.save(store.top).expect("save");
        saved = round * 10 - 1;
        let hash = client.read(found.link(0)).expect("read").hash;
        let written = client.write(found.link(0), &hash, round * 10, "", &[]);
        assert!(written.expect("write").0);
        let after = took * (round - 1) * 5 / 4 / STOPS;
        stop_while_saving(store, after * info.timer_hz / 10_000_000);
        // Nothing of it is left, once the driver has let go of its channel.
        wait_until_used(info, used);
    }
    done
}

/// Have `store` save, and stop it `after` ticks of the time counter later.
fn stop_while_saving(store: Store, after: u64) {
    let top = store.top;
    with_channel(top, Window::NONE, |connection, on_store, words| {
        let mut account = storage_account::Client(connection.object(on_store));
        let started = account.start_save(words, |_, _| ());
        started.map(drop).expect("start to save");
        yield_for(after);
        store.stop();
    });
}

/// Nobody asks it to, and no more calls come, but a store saves what changed within
/// about a second, and at once when it is asked to finish.
fn check_by_itself(info: &Env, client: &Client, manager: &Manager) {
    let store = Store::start(info, manager, false);
    let root = client.root(store.top).expect("root");
    let hash = client.set(&root, 21, &[]);
    yield_for(info.timer_hz * 3 / 2);
    store.stop();

    let store = Store::start(info, manager, false);
    let found = client.read(&client.root(store.top).expect("root"));
    assert_eq!(found.expect("read").hash, hash, "saved by itself");
    let hash = client.set(&client.root(store.top).expect("root"), 22, &[]);
    store.finish();

    let store = Store::start(info, manager, false);
    let found = client.read(&client.root(store.top).expect("root"));
    assert_eq!(found.expect("read").hash, hash, "saved when it finished");
    store.stop();
}

/// A store with no memory left for more can still save, however often it did, and
/// start again with the same memory.
fn check_full(info: &Env, client: &Client, manager: &Manager) {
    let store = Store::start_with(info, manager, false, SMALL);
    let root = client.root(store.top).expect("root");
    let text: String = ('a'..='z').cycle().take(LONGEST / 2).collect();
    let mut made = 0;
    let refused = loop {
        let last = client.read(&root).expect("read");
        let links: Vec<usize> = last.links.iter().flatten().map(OwnedSlot::number).collect();
        let text = &text[made as usize % text.len()..];
        let added = client.create(store.top).and_then(|next| {
            client.write(&next, &[], made, text, &links)?;
            client.write(&root, &last.hash, made, "", &[next.number()])
        });
        match added {
            Ok(_) => made += 1,
            Err(refused) => break refused,
        }
        if made % 50 == 0 {
            client.save(store.top).expect("save");
        }
    };
    assert!(is_refused::<()>(Err(refused), Kind::Overloaded));
    let (used, limit) = client.usage(store.top).expect("usage");
    assert!(used < limit * 3 / 4, "its memory was the limit");
    assert_eq!(client.save(store.top), Ok(true), "save with {made} refs");
    store.stop();

    let store = Store::start_with(info, manager, false, SMALL);
    assert_eq!(client.used(store.top), Ok(used));
    let root = client.root(store.top).expect("root");
    assert_eq!(client.read(&root).expect("read").number, made - 1);
    client.set(&root, 0, &[]);
    client.collect(store.top).expect("collect");
    client.save(store.top).expect("save");
    store.stop();
}

/// Changes in parts of the disk where nothing else changes, one kind at a time:
/// refs that were made, that were written, and that are gone, by themselves and
/// with their account.
fn check_apart(info: &Env, client: &Client, manager: &Manager) {
    /// Refs whose texts fill more than a block, but less of them than what the
    /// store looks through everything for.
    const FEW: u64 = 40;

    let mut store = Store::start(info, manager, false);
    let text: String = ('a'..='z').cycle().take(600).collect();
    let add = |account: usize, links: &[usize]| {
        let made = client.create(account).expect("a ref");
        let written = client.write(&made, &[], 1, &text, links);
        assert!(written.expect("write").0);
        made
    };
    // Saved, and as it was when it starts again.
    let restart = |store: Store| {
        client.save(store.top).expect("save");
        let usage = client.usage(store.top);
        store.stop();
        let store = Store::start(info, manager, false);
        assert_eq!(client.usage(store.top), usage);
        store
    };

    // From the root: the account that will end, one ref in the middle of others,
    // and two chains, one to be collected. What will be gone is between what will
    // stay: next to each other, all would go with the first of them.
    let (account, control) = client.child(store.top, LIMIT).expect("an account");
    let mut chain = add(store.top, &[]);
    let mut end = add(store.top, &[]);
    let mut middle = None;
    for number in 0..FEW {
        add(account.number(), &[]);
        chain = add(store.top, &[chain.number()]);
        end = add(store.top, &[end.number()]);
        if number == FEW / 2 {
            middle = Some(add(store.top, &[]));
        }
    }
    let middle = middle.expect("one in the middle");
    let links = [&account, &control, &chain, &middle, &end].map(OwnedSlot::number);
    client.set(&client.root(store.top).expect("root"), 0, &links);
    client.collect(store.top).expect("collect");
    store = restart(store);

    client.create(store.top).expect("a ref");
    store = restart(store);

    let found = client.read(&client.root(store.top).expect("root"));
    let found = found.expect("read");
    let hash = client.read(found.link(3)).expect("read").hash;
    let written = client.write(found.link(3), &hash, 2, "", &[]);
    let (_, hash) = written.expect("write");
    store = restart(store);
    let found = client.read(&client.root(store.top).expect("root"));
    let found = found.expect("read");
    assert_eq!(client.read(found.link(3)).expect("read").hash, hash);

    client.end(found.link(1)).expect("end the account");
    store = restart(store);

    let root = client.root(store.top).expect("root");
    let found = client.read(&root).expect("read");
    client.set(&root, 0, &[found.link(4)]);
    client.collect(store.top).expect("collect");
    restart(store).stop();
}

/// More than a few blocks of the disk, and less again; with nothing but `unused`
/// used in the end.
fn check_many(info: &Env, client: &Client, manager: &Manager, unused: u64) {
    let text: String = ('a'..='z').cycle().take(600).collect();
    let text_of = |number: u64| &text[number as usize % 500..];

    let store = Store::start(info, manager, false);
    let root = client.root(store.top).expect("root");
    let mut last: Vec<_> = Vec::new();
    for number in 1..=MANY {
        let next = client.create(store.top).expect("a ref");
        let links: Vec<usize> = last.iter().map(OwnedSlot::number).collect();
        let written = client.write(&next, &[], number, text_of(number), &links);
        assert!(written.expect("write").0);
        last = vec![next];
    }
    client.set(&root, 0, &[last[0].number()]);
    client.collect(store.top).expect("collect");
    client.save(store.top).expect("save");
    let used = client.used(store.top);
    store.stop();

    let store = Store::start(info, manager, false);
    assert_eq!(client.used(store.top), used);
    let root = client.root(store.top).expect("root");
    let mut found = client.read(&root).expect("read");
    for number in (1..=MANY).rev() {
        found = client.read(found.link(0)).expect("read");
        assert_eq!((found.number, &*found.text), (number, text_of(number)));
    }
    assert!(found.links.is_empty());

    client.set(&root, 0, &[]);
    client.collect(store.top).expect("collect");
    client.save(store.top).expect("save");
    store.stop();
    let store = Store::start(info, manager, false);
    let empty = client
        .read(&client.root(store.top).expect("root"))
        .expect("read");
    assert_eq!((empty.number, empty.links.len()), (0, 0));
    let used = client.used(store.top).expect("usage");
    assert!(
        used < unused + 100,
        "all but the root's value is given back"
    );
    store.stop();
}

/// Without its disk, a store says that it can't save, and still has everything.
fn check_failing_disk(info: &Env, client: &Client, manager: Manager) {
    let store = Store::start(info, &manager, false);
    let root = client.root(store.top).expect("root");
    client.save(store.top).expect("save");
    manager.stop();
    let hash = client.set(&root, 5, &[]);
    let failed: Result<bool, Error> = client.save(store.top);
    assert!(is_refused(failed, Kind::Failed), "save without a disk");
    let found = client.read(&root).expect("read");
    assert_eq!((found.number, found.hash), (5, hash));
    store.stop();
}
