//! The launcher (`interfaces/system/launcher.capnp`): keeps launch entries and
//! starts programs from them.
//!
//! It gets a storage account as its own state, as the programs it starts do from
//! it, and keeps everything there (`storage`, `list`), the entries (`entries`) and the
//! programs that were installed (`installed`): it can be stopped and started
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
mod installed;
mod list;
mod run;
mod running;
mod storage;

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
use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::launcher_capnp::launcher_bootstrap;
use sap_interfaces::launcher_capnp::{launcher as methods, program};
use sap_interfaces::methods::launcher as ordinals;
use sap_interfaces::rpc::launcher;
use sap_process::process_slot;
use sap_ring::{as_bytes, as_bytes_mut};
use sap_rpc::{
    Answer, Answered, Exception, Give, Gives, Listener, NoChannels, Postponed, RETURN_WORDS,
    Request, Serve, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::abi::object;
use sap_rt::objects::Pool;
use sap_rt::queue::{Queue, server_signal};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::threads::Threads;
use sap_rt::{parent, print, println, slots, startup, tcb};

use crate::entries::{Entries, New, NewProgram};
use crate::installed::{Contents, InstalledPrograms, program_hash};
use crate::run::{Accounts, Runner};
use crate::running::{Caller, End, Running, Shared};
use crate::storage::Storage;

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

/// The words of the results of `list` and `installed` without what is listed, and of each
/// `EntryStatus` and `InstalledProgram` without its texts and hashes.
const LIST_WORDS: usize = 4;
const STATUS_WORDS: usize = 4;
const INSTALLED_WORDS: usize = 2;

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

    let storage = Storage::new(import(bootstrap.get_state()));
    let collected = storage.collect(storage.own());
    collected.expect("launcher: its storage account");
    let entries = Entries::open(&storage, import(bootstrap.get_temporary()));
    let programs = InstalledPrograms::open(&storage);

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
        storage,
        entries: entries.expect("launcher: its entries"),
        programs: programs.expect("launcher: the installed programs"),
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
        // It has no objects of its own to give.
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
    storage: Storage,
    entries: Entries,
    programs: InstalledPrograms,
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
        let listed = self.entries.list(&self.storage, "", |entry| {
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

        let entry = self.entries.find(&self.storage, name)?;
        let program = match &entry.installed {
            None => None,
            Some(program) => Some(Contents::read(&self.storage, program.account.number())?),
        };
        self.running.make_room()?;
        let temporary = self.entries.temporary_for(&self.storage, &entry)?;
        let accounts = Accounts {
            state: entry.account.number(),
            temporary: temporary.account.number(),
        };
        match self.runner.start(&entry, program.as_ref(), accounts) {
            Ok(composition) => {
                self.running.add(name, composition, temporary);
                Ok(())
            }
            Err(exception) => {
                self.storage.end(temporary)?;
                Err(exception)
            }
        }
    }

    /// A program has ended: clean up after it, and answer who waits for that.
    fn ended(&mut self, end: End) {
        let program = self.running.remove(&end.name);
        let cleaned = self.storage.end(program.temporary);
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
        let entry = self.entries.find(&self.storage, name)?;
        self.storage.collect(entry.account.number())?;
        if !self.is_finishing {
            self.entries.set_started(&self.storage, name, false)?;
        }
        self.storage.save()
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
        self.entries.find(&self.storage, name)?;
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
        self.entries.find(&self.storage, name)?;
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

/// What an answer has room for, besides the results' own words.
struct ListRoom(usize);

impl ListRoom {
    fn new() -> Self {
        ListRoom(MAX_MESSAGE_LENGTH - RETURN_WORDS - LIST_WORDS)
    }

    /// Take room for something of `words` words, with texts and data of these `lengths` in
    /// bytes: whether there was as much.
    fn take(&mut self, words: usize, lengths: &[usize]) -> bool {
        let texts: usize = lengths.iter().map(|length| length / 8 + 1).sum();
        let left = self.0.checked_sub(words + texts);
        self.0 = left.unwrap_or(self.0);
        left.is_some()
    }
}

fn malformed() -> Exception {
    Exception::failed("malformed params")
}

/// Call `read` with the message `bytes`, which is copied to be aligned.
fn read_message<R>(
    bytes: &[u8],
    read: impl FnOnce(Reader<SegmentArray>) -> Result<R, Exception>,
) -> Result<R, Exception> {
    let mut words = vec![0u64; bytes.len().div_ceil(8)];
    as_bytes_mut(&mut words)[..bytes.len()].copy_from_slice(bytes);
    let segments = [as_bytes(&words)];
    let options = sap_rpc::reader_options(words.len());
    read(Reader::new(SegmentArray::new(&segments), options))
}

impl launcher::Server for Service {
    fn add(
        &mut self,
        _: &Request,
        params: methods::add_params::Reader,
        _: methods::add_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let program = params.get_program()?;
        let program = match program.which().map_err(|_| malformed())? {
            program::Boot(program) => NewProgram::Boot(name(program)?),
            program::Installed(hash) => {
                let found = self.programs.find(&self.storage, &program_hash(hash)?);
                NewProgram::Installed(found?)
            }
        };
        let new = New {
            name: name(params.get_name())?,
            program,
            storage: params.get_storage(),
            temporary: params.get_temporary(),
            settings: params.get_settings()?,
        };
        self.entries.add(&self.storage, new)?;
        self.storage.save()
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
        self.entries.set_started(&self.storage, name, true)?;
        self.storage.save()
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
        self.entries.find(&self.storage, name)?;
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
        self.entries.find(&self.storage, name)?;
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
        let mut room = ListRoom::new();
        let mut listed = Vec::new();
        let is_all = self.entries.list(&self.storage, after, |entry| {
            let hash = entry.installed.as_ref().map(|program| program.hash);
            let lengths = [entry.name.len(), entry.program.len(), size_of_val(&hash)];
            let has_room = room.take(STATUS_WORDS, &lengths);
            if has_room {
                listed.push((entry.name.clone(), entry.program.clone(), hash));
            }
            has_room
        })?;

        results.set_is_all(is_all);
        let mut entries = results.init_entries(listed.len() as u32);
        for (i, (name, program, hash)) in listed.iter().enumerate() {
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_name(name);
            entry.set_program(program);
            if let Some(hash) = hash {
                entry.set_installed(hash);
            }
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
        self.entries.remove(&self.storage, name)?;
        self.storage.save()
    }

    fn usage(
        &mut self,
        _: &Request,
        params: methods::usage_params::Reader,
        mut results: methods::usage_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let name = name(params.get_name())?;
        let entry = self.entries.find(&self.storage, name)?;
        let (used, limit) = self.storage.usage(entry.account.number())?;
        results.set_used(used);
        results.set_limit(limit);
        Ok(())
    }

    fn install(
        &mut self,
        _: &Request,
        params: methods::install_params::Reader,
        mut results: methods::install_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let manifest = params.get_manifest()?;
        let size = params.get_image_size();
        let (program, writer) = self.programs.install(&self.storage, manifest, size)?;
        results.set_program(&program);
        if let Some(writer) = writer {
            results.give_image(gives, Give::copy(writer));
        }
        Ok(())
    }

    fn complete_install(
        &mut self,
        _: &Request,
        params: methods::complete_install_params::Reader,
        _: methods::complete_install_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let program = program_hash(params.get_program())?;
        self.programs.complete(&self.storage, &program)?;
        self.storage.save()
    }

    fn uninstall(
        &mut self,
        _: &Request,
        params: methods::uninstall_params::Reader,
        _: methods::uninstall_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let program = program_hash(params.get_program())?;
        self.programs.uninstall(&self.storage, &program)?;
        self.storage.save()
    }

    fn installed(
        &mut self,
        _: &Request,
        params: methods::installed_params::Reader,
        mut results: methods::installed_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let after = match params.get_after()? {
            [] => None,
            hash => Some(program_hash(Ok(hash))?),
        };
        let mut room = ListRoom::new();
        let mut listed = Vec::new();
        let is_all = self
            .programs
            .list(&self.storage, after.as_ref(), |program| {
                let lengths = [program.name.len(), program.hash.len()];
                let has_room = room.take(INSTALLED_WORDS, &lengths);
                if has_room {
                    listed.push((program.hash, program.name.clone()));
                }
                has_room
            })?;

        results.set_is_all(is_all);
        let mut programs = results.init_programs(listed.len() as u32);
        for (i, (hash, name)) in listed.iter().enumerate() {
            let mut program = programs.reborrow().get(i as u32);
            program.set_hash(hash);
            program.set_name(name);
        }
        Ok(())
    }
}
