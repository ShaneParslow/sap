//! A thread that loads. It asks the supervisor for the next component to run (`Loading`),
//! builds its process, hands that over, and asks again; when there is none, it sleeps
//! until the supervisor signals.
//!
//! One signal wakes one thread, whatever it is about. So a thread that got something to do
//! signals in turn, for another to look whether there is more.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_interfaces::loader_capnp::{StartFailure, job, run};
use sap_interfaces::native_capnp::{self, native};
use sap_interfaces::rpc::{loading, running};
use sap_loader::{self as loader, Give, Launch, LoadError, Parent, Slots};
use sap_process::process_slot;
use sap_rpc::{Object, Window};
use sap_rt::abi::error;
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::addresses::Addresses;
use sap_rt::cnode::SlotRef;
use sap_rt::slots::{self, slot};
use sap_rt::sync::Mutex;
use sap_rt::{account, notification, println, sys, tcb};

use crate::pool::{self, Pool};
use crate::programs::{Hash, Programs};
use crate::source::{self, Source};

/// Memory for the messages of one call.
const WORDS: [u64; MAX_MESSAGE_LENGTH] = [0; MAX_MESSAGE_LENGTH];

/// What the threads have in common. Capabilities are named by their slots.
pub struct Shared {
    pub programs: Programs,
    /// The supervisor's `Loading`, and the notification it signals.
    pub loading: usize,
    pub signal: usize,
    pub asid_pool: usize,
    /// For the startup records of processes.
    pub user_end: usize,
    pub timer_hz: u64,
    pub cpus: usize,
    pub flags: usize,
    pub pool: Mutex<Pool>,
}

impl Shared {
    /// What building a process takes, but for its memory, with pages filled at `scratch`.
    pub fn parent(&self, scratch: usize) -> Parent {
        Parent {
            cnode: process_slot::CNODE,
            vspace: process_slot::VSPACE,
            asid_pool: self.asid_pool,
            authority: process_slot::TCB,
            untyped: 0,
            scratch,
            user_end: self.user_end,
            timer_hz: self.timer_hz,
            cpus: self.cpus,
            flags: self.flags,
        }
    }
}

/// The slots a thread uses, by their places in its range of them. All are empty between
/// components.
mod place {
    /// Where the two capabilities of a `Run` arrive.
    pub const ARRIVED: usize = 0;
    /// Where they are then: the component's `Running`, and the CNode with what it gets.
    pub const RUNNING: usize = 2;
    pub const CAPABILITIES: usize = 3;
    /// The component's parent, its account, and the memory its process is built from.
    pub const PARENT: usize = 4;
    pub const ACCOUNT: usize = 5;
    pub const MEMORY: usize = 6;
    /// What its image is read from.
    pub const IMAGE: usize = 7;
    /// For the objects of its process.
    pub const OBJECTS: usize = 8;
    pub const COUNT: usize = OBJECTS + 16;
}

/// One thread that loads.
pub struct Worker {
    shared: Arc<Shared>,
    /// Where it fills pages: one page.
    scratch: Addresses,
    /// The first of its `place::COUNT` slots.
    slots: usize,
}

/// What the supervisor wants to run (`Run` in `loader.capnp`).
struct Run {
    name: String,
    /// The slots of its `Running`, and of the CNode with its capabilities.
    running: usize,
    capabilities: usize,
    imports: usize,

    image: Hash,
    /// Whether its image is read from a source.
    has_image: bool,
    bootstrap_size: usize,
    /// How to start it, if its program is native.
    native: Option<Native>,
    priority: usize,
    max_priority: usize,
    cpu: usize,
}

/// What `Native` in `native.capnp` says.
struct Native {
    process_bits: u8,
    cnode_radix: usize,
    stack_pages: usize,
}

/// Why something couldn't be loaded.
#[derive(Debug)]
enum Failure {
    NoSuchImage,
    UnknownFormat,
    Source(source::Error),
    /// Its account doesn't have the memory for its process.
    Account,
    Load(LoadError),
    /// The supervisor didn't give its bootstrap message.
    Bootstrap,
}

impl From<LoadError> for Failure {
    fn from(error: LoadError) -> Self {
        Failure::Load(error)
    }
}

impl From<sys::Error> for Failure {
    fn from(error: sys::Error) -> Self {
        Failure::Load(LoadError::Sys(error))
    }
}

impl Failure {
    /// What the supervisor hears of it.
    fn reason(&self) -> StartFailure {
        match self {
            Failure::NoSuchImage => StartFailure::NoSuchImage,
            Failure::UnknownFormat => StartFailure::UnknownFormat,
            Failure::Account | Failure::Source(source::Error::Account(_)) => {
                StartFailure::TooLittleMemory
            }
            Failure::Source(_) => StartFailure::BadSource,
            Failure::Load(LoadError::BadImage(_) | LoadError::BadLaunch(_)) => {
                StartFailure::BadProgram
            }
            Failure::Load(LoadError::Sys(error)) if error.0 == error::NOT_ENOUGH_MEMORY => {
                StartFailure::TooLittleMemory
            }
            Failure::Load(_) | Failure::Bootstrap => StartFailure::Failed,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Only one that no thread runs goes, and its slots are empty.
        slots::free_range(self.slots, place::COUNT);
    }
}

impl Worker {
    /// One that nothing runs yet. None if there is no slot or address for it.
    pub fn new(shared: Arc<Shared>) -> Option<Worker> {
        Some(Worker {
            shared,
            scratch: Addresses::new(1).ok()?,
            slots: slots::alloc_range(place::COUNT)?,
        })
    }

    /// Load what there is to load, forever.
    pub fn run(&self) -> ! {
        let signal = self.shared.signal;
        loop {
            let Some(run) = self.next() else {
                notification::wait(signal).expect("loader: wait");
                continue;
            };
            notification::signal(signal).expect("loader: signal another thread");

            if let Err(failure) = self.load(&run) {
                report(&run, &failure);
            }
            for place in 0..place::COUNT {
                let _ = slot(self.slots + place).delete();
            }
        }
    }

    /// Ask the supervisor for the next component to run, if there is one.
    fn next(&self) -> Option<Run> {
        let window = Window {
            space: process_slot::CNODE,
            first: self.slots + place::ARRIVED,
            count: 2,
        };
        let mut supervisor = loading::Client(Object {
            capability: self.shared.loading,
            window,
        });

        let mut words = WORDS;
        let answer = match supervisor.next(&mut words, |_, _| ()) {
            Ok(answer) => answer,
            // The supervisor couldn't describe it, and has ended it.
            Err(sap_rpc::Error::Exception(_)) => {
                let signalled = notification::signal(self.shared.signal);
                signalled.expect("loader: have a thread ask again");
                return None;
            }
            Err(error) => panic!("loader: the supervisor doesn't answer: {error:?}"),
        };
        let results = answer.get().expect("loader: an answer");
        let job = results.get_job().expect("loader: a job");
        let run = match job.which().expect("loader: a job it knows") {
            job::Nothing(()) => return None,
            job::Run(run) => run.expect("loader: what to run"),
        };

        let capabilities = answer.capabilities();
        let name = run.get_name().ok().and_then(|name| name.to_str().ok());
        let image = run
            .get_image_hash()
            .ok()
            .and_then(|hash| hash.try_into().ok());
        Some(Run {
            name: name.unwrap_or_default().into(),
            running: self.keep(run.running_slot(&capabilities), place::RUNNING),
            capabilities: self.keep(run.capabilities_slot(&capabilities), place::CAPABILITIES),
            imports: run.get_imports() as usize,
            image: Hash(image.expect("loader: an image's hash")),
            has_image: run.get_has_image(),
            bootstrap_size: run.get_bootstrap_size() as usize,
            native: read_native(run),
            priority: run.get_priority() as usize,
            max_priority: run.get_max_priority() as usize,
            cpu: run.get_cpu() as usize,
        })
    }

    /// Move the capability in slot `arrived` to `place`: the slot of that. The supervisor
    /// may have revoked it meanwhile, and everything fails that is done with it.
    fn keep(&self, arrived: Option<usize>, place: usize) -> usize {
        let to = self.slots + place;
        if let Some(arrived) = arrived {
            let _ = slot(to).move_from(slot(arrived));
        }
        to
    }

    /// Build the process of `run`, hand it over, and start it.
    fn load(&self, run: &Run) -> Result<(), Failure> {
        let native = run.native.as_ref().ok_or(Failure::UnknownFormat)?;
        let [parent_cap, account, memory] =
            [place::PARENT, place::ACCOUNT, place::MEMORY].map(|place| self.slots + place);
        let given = |index| SlotRef::new(run.capabilities, index);
        slot(parent_cap).move_from(given(0))?;
        slot(account).move_from(given(1))?;
        let imports = (0..run.imports).map(|index| (given(2 + index), Give::Move));
        let imports: Vec<_> = imports.collect();

        // As long as the process is built from it.
        let image_read = if run.has_image {
            let blob = self.slots + place::IMAGE;
            slot(blob).move_from(given(2 + run.imports))?;
            let source = Source {
                blob,
                parent: parent_cap,
                account,
            };
            let read = || source::Image::read(&source, &run.image);
            Some(pool::while_waiting(&self.shared, read).map_err(Failure::Source)?)
        } else {
            None
        };
        let image = match &image_read {
            Some(image) => image.bytes(),
            None => {
                let image = self.shared.programs.find(&run.image);
                image.ok_or(Failure::NoSuchImage)?
            }
        };
        let bootstrap = read_bootstrap(run)?;

        let allocated = account::allocate(account, native.process_bits, slot(memory));
        allocated.map_err(|_| Failure::Account)?;
        let parent = Parent {
            untyped: memory,
            ..self.shared.parent(self.scratch.start())
        };
        let mut objects = Slots {
            next: self.slots + place::OBJECTS,
            end: self.slots + place::COUNT,
        };
        let launch = Launch {
            // The kernel holds priorities to this thread's own maximum.
            priority: run.priority,
            max_priority: run.max_priority,
            cpu: Some(run.cpu),
            cnode_radix: native.cnode_radix,
            stack_pages: native.stack_pages,
            spare_bits: None,
            parent_endpoint: Some(parent_cap),
            account: Some(account),
            imports: &imports,
            bootstrap: &bootstrap,
        };
        let process = loader::load(image, &parent, &mut objects, &launch)?;
        tcb::set_fault_handler(process.tcb, Some(parent_cap))?;
        drop(image_read);

        // Before it runs, so that the supervisor hears of its end after this.
        let mut words = WORDS;
        let mut running = running::Client(Object::new(run.running));
        let handed_over = running.hand_over(&mut words, |mut params, gives| {
            params.give_parts(gives, sap_rpc::Give::moved(process.parts));
        });
        handed_over.expect("loader: hand over to the supervisor");
        // It fails if the supervisor has ended it meanwhile.
        let _ = process.start();
        Ok(())
    }
}

/// Tell the supervisor that the component of `run` couldn't be loaded, and print why
/// unless it was stopped, which makes it fail anywhere.
fn report(run: &Run, failure: &Failure) {
    let mut words = WORDS;
    let mut running = running::Client(Object::new(run.running));
    let told = running.failed(&mut words, |mut params, _| {
        params.set_why(failure.reason());
    });
    let told = told.expect("loader: tell the supervisor");
    let results = told.get().expect("loader: the supervisor's answer");
    if !results.get_was_stopped() {
        println!(
            "loader: {} ({}) couldn't be loaded: {failure:?}",
            run.name, run.image
        );
    }
}

/// How to start the program of `run`, if it is native.
fn read_native(run: run::Reader) -> Option<Native> {
    if run.get_format() != native_capnp::FORMAT {
        return None;
    }
    let native: native::Reader = run.get_parameters().get_as().ok()?;
    Some(Native {
        process_bits: native.get_process_bits(),
        cnode_radix: native.get_cnode_bits() as usize,
        stack_pages: native.get_stack_pages() as usize,
    })
}

/// The bootstrap message of `run`, from the supervisor.
fn read_bootstrap(run: &Run) -> Result<Vec<u8>, Failure> {
    let mut bootstrap = Vec::new();
    let has_room = bootstrap.try_reserve_exact(run.bootstrap_size);
    has_room.map_err(|_| Failure::Bootstrap)?;

    let mut running = running::Client(Object::new(run.running));
    while bootstrap.len() < run.bootstrap_size {
        let mut words = WORDS;
        let answer = running.bootstrap(&mut words, |mut params, _| {
            params.set_offset(bootstrap.len() as u32);
        });
        let answer = answer.map_err(|_| Failure::Bootstrap)?;
        let part = answer
            .get()
            .ok()
            .and_then(|results| results.get_data().ok());
        match part {
            Some(part) if !part.is_empty() => bootstrap.extend_from_slice(part),
            _ => return Err(Failure::Bootstrap),
        }
    }
    Ok(bootstrap)
}
