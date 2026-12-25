//! The launcher (`interfaces/system/launcher.capnp`): keeps launch entries and
//! starts programs from them.
//!
//! It gets a storage account as its own state, as the programs it starts do from
//! it, and keeps everything there (`entries`): it can be stopped and started
//! again like any of them, and a launcher in another one's entry works the same.
//! Programs it starts through its supervisor and the resolver (`run`), neither of
//! which knows about entries or the store.
//!
//! The main thread has all that is remembered of the programs that run, and serves the
//! calls. Those that take until a program ends are answered then (`running`).

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod entries;
mod run;
mod running;

/// Generated from the component schema of `launcher`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod launcher_capnp {
        include!(concat!(env!("OUT_DIR"), "/launcher/launcher_capnp.rs"));
    }
    include!(concat!(env!("OUT_DIR"), "/rpc.rs"));
}

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::launcher_capnp::launcher_bootstrap;
use sap_interfaces::launcher_capnp::launcher as methods;
use sap_interfaces::methods::launcher as ordinals;
use sap_interfaces::rpc::launcher;
use sap_process::process_slot;
use sap_rpc::{
    Answer, Answered, Exception, Gives, Listener, NoChannels, Postponed, RETURN_WORDS, Request,
    Serve, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::queue::{Queue, server_signal};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::threads::Threads;
use sap_rt::{parent, print, println, slots, startup, tcb};

use crate::entries::{Entries, New};
use crate::run::{Accounts, Runner};
use crate::running::{Caller, End, Running, Shared};

/// Where the heap grows, and where the stacks of the threads are.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;
const STACKS: usize = 0x3c_0000_0000;
/// How large each of those is.
const STACK_PAGES: usize = 4;
/// The priority that all threads have, the component's own (`launcher.capnp`).
const PRIORITY: usize = 255;

/// The longest name of an entry, and of a program, in bytes: two fit in a
/// request to the resolver, and a component's name in what the supervisor takes.
const MAX_NAME: usize = 32;

/// The words of `list`'s results without the entries, and of each of those without its
/// texts.
const LIST_WORDS: usize = 4;
const STATUS_WORDS: usize = 3;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<launcher_bootstrap::Reader>()
        .expect("launcher: bootstrap message");
    let import = |index| startup::import(startup, index).expect("launcher: no such import");
    print::set_log(import(bootstrap.get_log()));

    let entries = Entries::open(
        import(bootstrap.get_state()),
        import(bootstrap.get_temporary()),
    );

    // What the threads wait for, and the locks of what they share.
    let mut notifications = Pool::new(object::NOTIFICATION);
    let mut notification = || notifications.take().expect("launcher: a notification");
    // The one that its parent signals, too.
    let own = slots::alloc().expect("launcher: a slot");
    parent::notification(own).expect("launcher: its notification");
    tcb::bind_notification(process_slot::TCB, own).expect("launcher: bind its notification");
    let own_signal = server_signal(own).expect("launcher: a signal of its own");
    let was_started = notification();
    let shared = Arc::new(Shared {
        started: Queue::new(was_started, notification()),
        was_started,
        ended: Queue::new(own_signal, notification()),
    });

    let mut service = Service {
        entries: entries.expect("launcher: its state"),
        runner: Runner::new(
            import(bootstrap.get_supervisor()),
            import(bootstrap.get_resolver()),
        ),
        running: Running::new(shared.clone(), Threads::new(STACKS, STACK_PAGES, PRIORITY)),
        shared,
        replies: Pool::new(object::REPLY),
        is_finishing: false,
    };
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: service.next_reply(),
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        // No call on a launcher brings capabilities.
        window: Window::NONE,
    };
    service.start_again();

    let mut answer = [0; MAX_MESSAGE_LENGTH];
    let error = listener.run_with(&mut NoChannels, &mut answer, &mut service);
    panic!("launcher: receive: {error:?}");
}

struct Service {
    entries: Entries,
    runner: Runner,
    running: Running,
    shared: Arc<Shared>,
    replies: Pool,
    /// Whether it exits once no program runs.
    is_finishing: bool,
}

impl Service {
    /// Start the programs that ran when the last launcher with this state ended.
    fn start_again(&mut self) {
        let mut names: Vec<String> = Vec::new();
        let listed = self.entries.list("", |entry| {
            if entry.is_started {
                names.push(entry.name.clone());
            }
            true
        });
        listed.expect("launcher: its entries");

        // In the order they were added.
        for name in names.iter().rev() {
            if let Err(error) = self.begin(name) {
                println!("{name} isn't started again: {error:?}");
            }
        }
    }

    /// Start the program of the entry `name`, unless it runs.
    fn begin(&mut self, name: &str) -> Result<(), Exception> {
        if self.running.has(name) {
            return Ok(());
        }
        if self.is_finishing {
            return Err(Exception::failed("the launcher is about to end"));
        }

        let entry = self.entries.find(name)?;
        self.running.make_room()?;
        let temporary = self.entries.temporary_for(&entry)?;
        let accounts = Accounts {
            state: entry.account.number(),
            temporary: temporary.account.number(),
        };
        match self.runner.start(&entry, accounts) {
            Ok(composition) => {
                self.running.add(name, composition, temporary);
                Ok(())
            }
            Err(exception) => {
                self.entries.end(temporary)?;
                Err(exception)
            }
        }
    }

    /// A program has ended: clean up after it, and answer who waits for that.
    fn ended(&mut self, end: End) {
        let program = self.running.remove(&end.name);
        let cleaned = self.entries.end(program.temporary);
        let cleaned = cleaned.and_then(|()| self.clean(&end.name));
        if let Err(error) = &cleaned {
            println!("after {} ended: {error:?}", end.name);
        }

        let how = cleaned.and(end.how);
        let mut words = [0; MAX_MESSAGE_LENGTH];
        for caller in program.callers {
            let reply = match (caller, how) {
                (Caller::Run(caller), Ok(ended)) => {
                    caller.results::<methods::run_results::Owned>(&mut words, |results| {
                        ended.write(results.init_end());
                        Ok(())
                    })
                }
                (Caller::Stop(caller), Ok(_)) => {
                    caller.results::<methods::stop_results::Owned>(&mut words, |_| Ok(()))
                }
                (Caller::Finish(caller), Ok(_)) => {
                    caller.results::<methods::finish_results::Owned>(&mut words, |_| Ok(()))
                }
                (
                    Caller::Run(caller) | Caller::Stop(caller) | Caller::Finish(caller),
                    Err(exception),
                ) => caller.exception(&mut words, &exception),
            };
            self.replies.give_back(reply);
        }
    }

    /// Free what the program of the entry `name` made and didn't keep, however it ended.
    /// It isn't to run any more, unless it was the launcher that had it finish.
    fn clean(&mut self, name: &str) -> Result<(), Exception> {
        self.entries.collect(&self.entries.find(name)?)?;
        if !self.is_finishing {
            self.entries.set_started(name, false)?;
        }
        self.entries.save()
    }

    /// Have `caller` answered when the program that `request`, a `run`, names has ended.
    /// Fails if it can't be started.
    fn run_for(&mut self, request: &Request, caller: Postponed) -> Result<(), Exception> {
        let params = request.params::<methods::run_params::Owned>()?;
        let name = name(params.get_name())?;
        self.begin(name)?;
        self.running.answer_later(name, Caller::Run(caller));
        Ok(())
    }

    /// Stop the program that `request`, a `stop`, names, and have `caller` answered when
    /// it has ended: whether it runs.
    fn stop_for(&mut self, request: &Request, caller: Postponed) -> Result<bool, Exception> {
        let params = request.params::<methods::stop_params::Owned>()?;
        let name = name(params.get_name())?;
        self.entries.find(name)?;
        if !self.running.has(name) {
            return Ok(false);
        }
        self.running.stop(name);
        self.running.answer_later(name, Caller::Stop(caller));
        Ok(true)
    }

    /// The same for a `finish`.
    fn finish_for(&mut self, request: &Request, caller: Postponed) -> Result<bool, Exception> {
        let params = request.params::<methods::finish_params::Owned>()?;
        let name = name(params.get_name())?;
        self.entries.find(name)?;
        if !self.running.has(name) {
            return Ok(false);
        }
        self.running.finish(name);
        self.running.answer_later(name, Caller::Finish(caller));
        Ok(true)
    }

    /// Exit if that is all that is left to do. What there is to keep was saved as each
    /// program ended.
    fn exit_if_finished(&self) {
        if self.is_finishing && self.running.is_empty() {
            sap_rt::exit(0);
        }
    }
}

impl Serve for Service {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let method = request.method;
        let ordinal = match method.interface == launcher::INTERFACE {
            true => usize::from(method.ordinal),
            false => return launcher::serve(self, request, answer),
        };
        let is_later = match (ordinal, request.postpone()) {
            (ordinals::RUN, Some(caller)) => self.run_for(request, caller).map(|()| true),
            (ordinals::STOP, Some(caller)) => self.stop_for(request, caller),
            (ordinals::FINISH, Some(caller)) => self.finish_for(request, caller),
            _ => Ok(false),
        };
        match is_later {
            Ok(true) => answer.postponed(),
            Ok(false) => launcher::serve(self, request, answer),
            Err(exception) => answer.exception(&exception),
        }
    }

    fn signalled(&mut self) {
        while let Some(end) = self.shared.ended.try_take() {
            self.ended(end);
        }
        self.exit_if_finished();
    }

    /// Have the programs finish, and then exit. Those that were started, the next launcher
    /// starts again.
    fn finish(&mut self) {
        self.is_finishing = true;
        self.running.finish_all();
        self.exit_if_finished();
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("launcher: a reply object")
    }
}

/// The name in a call's params, if it can be one.
fn name<'a>(text: capnp::Result<capnp::text::Reader<'a>>) -> Result<&'a str, Exception> {
    let name = text?.to_str()?;
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Exception::failed("a name that is empty or too long"));
    }
    Ok(name)
}

impl launcher::Server for Service {
    fn add(
        &mut self,
        _: &Request,
        params: methods::add_params::Reader,
        _: methods::add_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.entries.add(&New {
            name: name(params.get_name())?,
            program: name(params.get_program())?,
            storage: params.get_storage(),
            temporary: params.get_temporary(),
            settings: params.get_settings()?,
        })?;
        self.entries.save()
    }

    /// One that is waited for is answered later (`run_for`).
    fn run(
        &mut self,
        _: &Request,
        _: methods::run_params::Reader,
        _: methods::run_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Err(Exception::failed("a run that nobody waits for"))
    }

    fn start(
        &mut self,
        _: &Request,
        params: methods::start_params::Reader,
        _: methods::start_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = name(params.get_name())?;
        self.begin(name)?;
        self.entries.set_started(name, true)?;
        self.entries.save()
    }

    /// One that is waited for, of a program that runs, is answered later (`stop_for`).
    fn stop(
        &mut self,
        _: &Request,
        params: methods::stop_params::Reader,
        _: methods::stop_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = name(params.get_name())?;
        self.entries.find(name)?;
        self.running.stop(name);
        Ok(())
    }

    /// One that is waited for, of a program that runs, is answered later (`finish_for`).
    fn finish(
        &mut self,
        _: &Request,
        params: methods::finish_params::Reader,
        _: methods::finish_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = name(params.get_name())?;
        self.entries.find(name)?;
        self.running.finish(name);
        Ok(())
    }

    fn list(
        &mut self,
        _: &Request,
        params: methods::list_params::Reader,
        mut results: methods::list_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let after = params.get_after()?.to_str()?;
        // What an answer has room for, besides the results' own words.
        let mut room = MAX_MESSAGE_LENGTH - RETURN_WORDS - LIST_WORDS;
        let mut listed: Vec<(String, String)> = Vec::new();
        let is_all = self.entries.list(after, |entry| {
            let texts = [&entry.name, &entry.program];
            let words: usize = texts.iter().map(|text| text.len() / 8 + 1).sum();
            let has_room = STATUS_WORDS + words <= room;
            if has_room {
                room -= STATUS_WORDS + words;
                listed.push((entry.name.clone(), entry.program.clone()));
            }
            has_room
        })?;

        results.set_is_all(is_all);
        let mut entries = results.init_entries(listed.len() as u32);
        for (i, (name, program)) in listed.iter().enumerate() {
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_name(name);
            entry.set_program(program);
            entry.set_is_running(self.running.has(name));
        }
        Ok(())
    }

    fn remove(
        &mut self,
        _: &Request,
        params: methods::remove_params::Reader,
        _: methods::remove_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = name(params.get_name())?;
        if self.running.has(name) {
            return Err(Exception::failed("its program runs"));
        }
        self.entries.remove(name)?;
        self.entries.save()
    }

    fn usage(
        &mut self,
        _: &Request,
        params: methods::usage_params::Reader,
        mut results: methods::usage_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let entry = self.entries.find(name(params.get_name())?)?;
        let (used, limit) = self.entries.usage(&entry)?;
        results.set_used(used);
        results.set_limit(limit);
        Ok(())
    }
}
