//! The launcher (`interfaces/system/launcher.capnp`) and what it is for: a
//! program that is started again from the same entry finds what it kept, a
//! capability included, whatever ended meanwhile, and nobody else does.
//!
//! The program is `tally`, which exits with how often it has run on its state, or
//! with 0 if it couldn't store that.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::SERVICE_PRIORITY;
use sap_interfaces::rpc::launcher;
use sap_interfaces::store_capnp::ACCOUNT_COST;
use sap_interfaces::supervisor_capnp::end;
use sap_ring::as_bytes_mut;
use sap_rpc::{Error, Kind, Object};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::queue::Queue;
use sap_rt::threads::Threads;
use sap_rt::{account, println, slots};

use crate::Env;
use crate::components::launcher_capnp::launcher_bootstrap;
use crate::components::tally_capnp::tally_bootstrap;
use crate::processes::{Component, Ended, To, finish, start, stop, wait};
use crate::store::{Client, is_refused};

/// What the launcher's state may take, and each entry's.
const STATE: u64 = 64 * 1024;
const STORAGE: u64 = 4096;

/// What programs may use in temporary accounts, and one run of one.
const ALL_TEMPORARY: u64 = 4096;
const TEMPORARY: u64 = 1024;

/// Memory for the messages of one call.
const WORDS: [u64; MAX_MESSAGE_LENGTH] = [0; MAX_MESSAGE_LENGTH];

/// A launcher that runs.
pub struct Launcher {
    /// The supervisor's handle to it, and after it the launcher's export.
    handle: usize,
    pub export: usize,
}

impl Launcher {
    /// Start one with the storage account in slot `state` as its state, and the one
    /// in slot `temporary` for its programs' temporary ones.
    pub fn start(info: &Env, state: usize, temporary: usize) -> Self {
        let mut scratch = [0u64; 16];
        let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
        let mut message = Builder::new(&mut allocator);
        let mut bootstrap = message.init_root::<launcher_bootstrap::Builder>();
        bootstrap.set_endpoint(0);
        bootstrap.set_supervisor(1);
        bootstrap.set_resolver(2);
        bootstrap.set_state(3);
        bootstrap.set_log(4);
        bootstrap.set_temporary(5);
        let segments = message.get_segments_for_output();

        let component = Component {
            routes: &[
                To::Serve,
                To::Supervisor,
                To::Client("resolver", "resolver"),
                To::Passed(0),
                To::Client("log", "log"),
                To::Passed(1),
            ],
            exports: &["launcher"],
            // For a few programs at once.
            reservation: 16 << 20,
            finishes: true,
            stack_pages: 16,
            priority: SERVICE_PRIORITY,
            max_priority: SERVICE_PRIORITY,
            ..Component::new("launcher", &info.launcher_hash, segments[0])
        };
        let (handle, export) =
            start(info, &component, &[state, temporary]).expect("start a launcher");
        Launcher { handle, export }
    }

    /// End it in the middle of whatever it does.
    pub fn stop(self) {
        stop(self.handle);
        assert_eq!(wait(self.handle), Ok(Ended::Stopped));
        slots::free_range(self.handle, 2);
    }

    /// Have it end in good order.
    fn finish(self) {
        finish(self.handle);
        assert_eq!(wait(self.handle), Ok(Ended::Exited(0)));
        slots::free_range(self.handle, 2);
    }

    pub fn client(&self) -> launcher::Client<Object> {
        launcher::Client(Object::new(self.export))
    }

    fn add(&self, name: &str, program: &str, storage: u64, temporary: u64) -> Result<(), Error> {
        self.add_with(name, program, storage, temporary, &[])
    }

    fn add_with(
        &self,
        name: &str,
        program: &str,
        storage: u64,
        temporary: u64,
        settings: &[u8],
    ) -> Result<(), Error> {
        let mut words = WORDS;
        let added = self.client().add(&mut words, |mut params, _| {
            params.set_name(name);
            params.reborrow().init_program().set_boot(program);
            params.set_storage(storage);
            params.set_temporary(temporary);
            params.set_settings(settings);
        });
        added.map(drop)
    }

    pub fn run(&self, name: &str) -> Result<Ended, Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let reply = client.run(&mut words, |mut params, _| params.set_name(name))?;
        let end = reply.get()?.get_end().expect("run: how it ended");
        Ok(match end.which().expect("run: how it ended") {
            end::Exited(code) => Ended::Exited(code),
            end::Faulted(label) => Ended::Faulted(label),
            end::Stopped(()) => Ended::Stopped,
            end::NotStarted(why) => Ended::NotStarted(why.expect("run: why it didn't start")),
        })
    }

    /// Start the program of the entry `name`, to run until it ends.
    fn start_entry(&self, name: &str) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let started = client.start(&mut words, |mut params, _| params.set_name(name));
        started.map(drop)
    }

    fn stop_entry(&self, name: &str) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let stopped = client.stop(&mut words, |mut params, _| params.set_name(name));
        stopped.map(drop)
    }

    fn finish_entry(&self, name: &str) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let finished = client.finish(&mut words, |mut params, _| params.set_name(name));
        finished.map(drop)
    }

    /// Wait until the program of the entry `name`, which was started and stays, has kept
    /// something.
    fn wait_until_kept(&self, name: &str, before: u64) {
        while self.used(name).expect("usage") <= before {
            sap_rt::sys::yield_now();
        }
    }

    /// The names of all entries, the last one added first, and which of them run.
    fn list(&self) -> Vec<(String, bool)> {
        let mut listed: Vec<(String, bool)> = Vec::new();
        loop {
            let after = listed.last().map_or("", |(name, _)| name).to_string();
            let mut words = WORDS;
            let mut client = self.client();
            let reply = client.list(&mut words, |mut params, _| params.set_after(&after));
            let reply = reply.expect("list");
            let results = reply.get().expect("list");
            for entry in results.get_entries().expect("list: the entries") {
                let name = entry.get_name().expect("list: a name");
                let name = name.to_str().expect("list: a name").to_string();
                listed.push((name, entry.get_is_running()));
            }
            if results.get_is_all() {
                return listed;
            }
        }
    }

    pub fn remove(&self, name: &str) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let removed = client.remove(&mut words, |mut params, _| params.set_name(name));
        removed.map(drop)
    }

    fn used(&self, name: &str) -> Result<u64, Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let reply = client.usage(&mut words, |mut params, _| params.set_name(name))?;
        let results = reply.get()?;
        assert_eq!(results.get_limit(), STORAGE);
        Ok(results.get_used())
    }
}

pub fn check_launcher(info: &Env) {
    let store = Client::new();
    let other = OtherThread::start();
    let memory = || account::usage(info.account).expect("check's account").used;
    let (memory_before, slots_before) = (memory(), slots::in_use());
    let stored_before = store.used(info.store).expect("usage");
    let (state, control) = store.child(info.store, STATE).expect("an account");
    let temporary_before = store.used(info.temporary).expect("usage");
    let temporary = store.child(info.temporary, ALL_TEMPORARY);
    let (temporary, temporary_control) = temporary.expect("a temporary account");
    let in_temporary = || store.used(&temporary).expect("usage");
    let no_temporary = in_temporary();
    let stored = || store.used(&state).expect("usage");

    // Two entries of one program: each has its own count.
    let launcher = Launcher::start(info, state.number(), temporary.number());
    let nothing = stored();
    launcher
        .add("first", "tally", STORAGE, TEMPORARY)
        .expect("add");
    let one_entry = stored();
    launcher
        .add("second", "tally", STORAGE, TEMPORARY)
        .expect("add");
    let run = |launcher: &Launcher, name| launcher.run(name).expect("run");
    assert_eq!(run(&launcher, "first"), Ended::Exited(1), "a first run");
    assert_eq!(
        run(&launcher, "first"),
        Ended::Exited(2),
        "it has kept that"
    );
    assert_eq!(run(&launcher, "second"), Ended::Exited(1), "another entry");

    assert_eq!(in_temporary(), no_temporary, "it goes with the run");

    // What a run leaves unused is freed: the third takes no more than two.
    let used = launcher.used("first").expect("usage");
    assert_eq!(launcher.used("second"), Ok(used), "after one run and two");
    assert_eq!(run(&launcher, "first"), Ended::Exited(3));
    assert_eq!(launcher.used("first"), Ok(used));

    check_refusals(&launcher, stored);

    let launcher = check_several(info, launcher, &other, (state.number(), temporary.number()));
    assert_eq!(in_temporary(), no_temporary, "it goes with each run");

    // The launcher ends, and another one goes on from the same state. What one
    // that ends halfway can leave, an account and a ref in no entry, is freed.
    launcher.stop();
    let two_entries = stored();
    store.child(&state, STORAGE).expect("an account");
    store.create(&state).expect("a ref");
    store.child(&temporary, TEMPORARY).expect("an account");
    let launcher = Launcher::start(info, state.number(), temporary.number());
    launcher.used("first").expect("usage");
    assert_eq!(in_temporary(), no_temporary, "what a run left");
    assert_eq!(run(&launcher, "first"), Ended::Exited(4), "a new launcher");
    assert_eq!(run(&launcher, "second"), Ended::Exited(4));

    // Entries go, from the end and from between others, with their state.
    assert_eq!(stored(), two_entries, "what was in no entry");
    launcher
        .add("third", "tally", STORAGE, TEMPORARY)
        .expect("add");
    launcher
        .remove("second")
        .expect("remove one between others");
    let gone = launcher.run("second");
    assert!(is_refused(gone, Kind::Failed), "an entry removed");
    assert_eq!(run(&launcher, "first"), Ended::Exited(5), "one before it");
    assert_eq!(
        run(&launcher, "third"),
        Ended::Exited(1),
        "and one after it"
    );
    launcher.remove("third").expect("remove the last");
    assert!(stored() < two_entries);
    launcher.remove("first").expect("remove the only one");
    launcher
        .add("first", "tally", STORAGE, TEMPORARY)
        .expect("add it again");
    assert_eq!(stored(), one_entry);
    assert_eq!(
        run(&launcher, "first"),
        Ended::Exited(1),
        "with a new state"
    );
    launcher.remove("first").expect("remove");
    assert_eq!(stored(), nothing + 8, "only an empty root is left");

    launcher.stop();
    store.end(&control).expect("end");
    store.end(&temporary_control).expect("end");
    drop((state, control, temporary, temporary_control));
    assert_eq!(store.used(info.temporary), Ok(temporary_before));
    assert_eq!(store.used(info.store), Ok(stored_before), "what was stored");
    assert_eq!(memory(), memory_before, "the memory it took");
    assert_eq!(slots::in_use(), slots_before);
    println!(
        "a program started again from its launch entry finds what it kept, also after the \
         launcher was stopped, and nothing else does, and an empty temporary account each \
         time; several run at once, and again with the next launcher unless they were \
         stopped; removed entries leave nothing"
    );
}

/// A thread that runs an entry's program and waits for its end, while this one goes on.
struct OtherThread {
    /// The launcher's export and the entry's name, and what is signalled for them.
    runs: Arc<Queue<(usize, &'static str)>>,
    ends: Arc<Queue<Result<Ended, Error>>>,
    ended: usize,
}

impl OtherThread {
    fn start() -> Self {
        let mut pool = Pool::new(object::NOTIFICATION);
        let mut notification = || pool.take().expect("a notification");
        let (asked, ended) = (notification(), notification());
        let runs = Arc::new(Queue::new(asked, notification()));
        let ends = Arc::new(Queue::new(ended, notification()));

        let (from, to) = (runs.clone(), ends.clone());
        let work = move || -> ! {
            loop {
                let (export, name) = from.take(asked);
                // Only for its export.
                let launcher = Launcher { handle: 0, export };
                to.add(launcher.run(name));
            }
        };
        let mut threads = Threads::new(8);
        threads.start(Box::new(work)).expect("a thread");
        OtherThread { runs, ends, ended }
    }

    fn run(&self, launcher: &Launcher, name: &'static str) {
        self.runs.add((launcher.export, name));
    }

    /// How what it ran ended.
    fn end(&self) -> Result<Ended, Error> {
        self.ends.take(self.ended)
    }
}

/// Programs that run at the same time, until they are stopped, or the launcher is: the
/// next one, which this gives back, starts them again. `accounts` are those for its state
/// and what is temporary. It has the entries "first" and "second".
fn check_several(
    info: &Env,
    launcher: Launcher,
    other: &OtherThread,
    accounts: (usize, usize),
) -> Launcher {
    let mut scratch = [0u64; 8];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    message
        .init_root::<tally_bootstrap::Builder>()
        .set_stays(true);
    let settings = message.get_segments_for_output()[0];
    for name in ["third", "fourth"] {
        let added = launcher.add_with(name, "tally", STORAGE, TEMPORARY, settings);
        added.expect("add one that stays");
        launcher.start_entry(name).expect("start it");
    }

    // Neither keeps the launcher from its other calls, nor another program from running.
    let listed = |running: &[&str]| {
        ["fourth", "third", "second", "first"]
            .map(|name| (name.to_string(), running.contains(&name)))
    };
    assert_eq!(launcher.list(), listed(&["third", "fourth"]));
    assert_eq!(launcher.run("second"), Ok(Ended::Exited(2)));
    launcher.start_entry("third").expect("it runs already");
    let refused = launcher.remove("third");
    assert!(is_refused(refused, Kind::Failed), "one that runs stays");

    // Whoever waits for one hears that it was stopped, whoever started it.
    other.run(&launcher, "third");
    launcher.stop_entry("fourth").expect("stop it");
    launcher.stop_entry("fourth").expect("it doesn't run");
    assert_eq!(launcher.list(), listed(&["third"]));
    launcher.stop_entry("third").expect("stop it");
    assert_eq!(other.end(), Ok(Ended::Stopped));
    assert_eq!(launcher.list(), listed(&[]));

    // One that was started runs again with the next launcher, one that was stopped or
    // only run doesn't.
    launcher.start_entry("fourth").expect("start it again");
    launcher.start_entry("third").expect("start it again");
    launcher.stop_entry("third").expect("stop it again");
    other.run(&launcher, "second");
    assert_eq!(other.end(), Ok(Ended::Exited(3)));
    launcher.stop();
    let launcher = Launcher::start(info, accounts.0, accounts.1);
    assert_eq!(launcher.list(), listed(&["fourth"]));
    launcher.stop_entry("fourth").expect("stop it");

    // One that is asked to finish ends by itself, with its count, not in the middle of
    // something, as one that is stopped.
    let added = launcher.add_with("fifth", "tally", STORAGE, TEMPORARY, settings);
    added.expect("add one that stays");
    let nothing = launcher.used("fifth").expect("usage");
    launcher.start_entry("fifth").expect("start it");
    launcher.wait_until_kept("fifth", nothing);
    other.run(&launcher, "fifth");
    launcher.finish_entry("fifth").expect("have it finish");
    launcher.finish_entry("fifth").expect("it doesn't run");
    assert!(launcher.finish_entry("nobody").is_err(), "no such entry");
    assert_eq!(other.end(), Ok(Ended::Exited(1)));

    // So does the launcher, after its programs, which run again with the next one.
    launcher.remove("fifth").expect("remove it");
    let added = launcher.add_with("fifth", "tally", STORAGE, TEMPORARY, settings);
    added.expect("add it again");
    launcher.start_entry("fifth").expect("start it");
    launcher.wait_until_kept("fifth", nothing);
    launcher.finish();
    let launcher = Launcher::start(info, accounts.0, accounts.1);
    let running: Vec<String> = launcher
        .list()
        .into_iter()
        .filter_map(|(name, is_running)| is_running.then_some(name))
        .collect();
    assert_eq!(running, ["fifth"], "what runs with the next launcher");
    launcher.stop_entry("fifth").expect("stop it");
    for name in ["third", "fourth", "fifth"] {
        launcher.remove(name).expect("remove it");
    }
    launcher
}

/// What a launcher refuses, which changes nothing: with the entries "first" and
/// "second".
fn check_refusals(launcher: &Launcher, stored: impl Fn() -> u64) {
    let before = stored();
    let twice = launcher.add("first", "tally", STORAGE, TEMPORARY);
    assert!(is_refused(twice, Kind::Failed), "a name in use");
    let large = launcher.add("large", "tally", STATE + 1, 0);
    assert!(
        is_refused(large, Kind::Failed),
        "more than the launcher has"
    );
    let long = "a name that is far too long to be one";
    for name in ["", long] {
        assert!(is_refused(
            launcher.add(name, "tally", 0, TEMPORARY),
            Kind::Failed
        ));
    }
    for unknown in [launcher.run("nobody").map(drop), launcher.remove("nobody")] {
        assert!(is_refused(unknown, Kind::Failed), "no such entry");
    }
    assert_eq!(stored(), before, "refused calls store nothing");

    // No such program; one with an argument that an entry doesn't give; one that can't keep
    // its state.
    let entries = [
        ("missing", "no-such-program", STORAGE),
        ("probe", "probe", STORAGE),
    ];
    for (name, program, storage) in entries {
        launcher.add(name, program, storage, 0).expect("add");
        let refused = launcher.run(name);
        assert!(is_refused(refused, Kind::Failed), "{program}");
        launcher.remove(name).expect("remove");
    }
    let too_much = ALL_TEMPORARY + 1;
    launcher
        .add("greedy", "tally", STORAGE, too_much)
        .expect("add");
    let refused = launcher.run("greedy");
    assert!(is_refused(refused, Kind::Failed), "more than there is");
    launcher.remove("greedy").expect("remove");
    launcher.add("full", "tally", 0, TEMPORARY).expect("add");
    let failed = launcher.run("full").expect("run one that fails");
    assert_eq!(failed, Ended::Exited(0), "without any storage");
    launcher.remove("full").expect("remove");
    assert_eq!(stored(), before, "and removed entries leave nothing");

    // Until the launcher's own account is full; then those all go.
    let mut made = 0;
    let refused = loop {
        match launcher.add(&alloc::format!("many{made}"), "tally", STORAGE, TEMPORARY) {
            Ok(()) => made += 1,
            Err(refused) => break refused,
        }
    };
    assert!(is_refused::<()>(Err(refused), Kind::Overloaded));
    assert!(made as u64 > STATE / (4 * ACCOUNT_COST), "{made} entries");
    for i in 0..made {
        let removed = launcher.remove(&alloc::format!("many{i}"));
        removed.expect("remove the first of many");
    }
    assert_eq!(stored(), before);
}
