//! The programs that run, and who waits for them to end. A thread for each waits for its
//! composition's end, so that the main one can go on serving, and tells that one through
//! a queue.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use sap_rpc::{Exception, Kind, Postponed};
use sap_rt::println;
use sap_rt::queue::Queue;
use sap_rt::threads::Threads;

use crate::run::{Composition, Ended};
use crate::storage::Made;

/// What the threads have in common.
pub struct Shared {
    /// What there is to wait for, for threads that don't, and what is signalled when
    /// there is something.
    pub started: Queue<Waited>,
    pub was_started: usize,
    /// For the main thread.
    pub ended: Queue<End>,
}

/// A program that was started.
pub struct Waited {
    name: String,
    composition: Arc<Composition>,
}

/// The program of the entry `name` has ended.
pub struct End {
    pub name: String,
    pub how: Result<Ended, Exception>,
}

/// A call to answer when a program has ended.
pub enum Caller {
    /// Who hears how it did.
    Run(Postponed),
    /// Who had it stopped, or asked it to finish.
    Stop(Postponed),
    Finish(Postponed),
}

/// A program that runs.
pub struct Program {
    composition: Arc<Composition>,
    /// Its temporary account.
    pub temporary: Made,
    pub callers: Vec<Caller>,
}

pub struct Running {
    /// By the names of their entries.
    programs: BTreeMap<String, Program>,
    shared: Arc<Shared>,
    threads: Threads,
}

impl Running {
    /// None yet.
    pub fn new(shared: Arc<Shared>, threads: Threads) -> Self {
        Running {
            programs: BTreeMap::new(),
            shared,
            threads,
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.programs.contains_key(name)
    }

    /// Make sure that there is a thread for one more program.
    pub fn make_room(&mut self) -> Result<(), Exception> {
        // One whose program has ended waits for the next.
        if self.programs.len() < self.threads.started() {
            return Ok(());
        }
        let shared = self.shared.clone();
        let started = self.threads.start(Box::new(move || wait_for_each(&shared)));
        started.map_err(|error| {
            println!("no thread for another program: {error:?}");
            Exception::new(Kind::Overloaded, "the launcher can't start a thread for it")
        })
    }

    /// The program of the entry `name` was started, after `make_room`.
    pub fn add(&mut self, name: &str, composition: Composition, temporary: Made) {
        let composition = Arc::new(composition);
        self.shared.started.add(Waited {
            name: name.into(),
            composition: composition.clone(),
        });
        let program = Program {
            composition,
            temporary,
            callers: Vec::new(),
        };
        self.programs.insert(name.into(), program);
    }

    /// Have `caller` answered when the program `name`, which runs, has ended.
    pub fn answer_later(&mut self, name: &str, caller: Caller) {
        let program = self.programs.get_mut(name);
        program.expect("launcher: it runs").callers.push(caller);
    }

    /// Have the program `name` stopped, if it runs.
    pub fn stop(&self, name: &str) {
        if let Some(program) = self.programs.get(name) {
            // It fails if the program has just ended.
            let _ = program.composition.stop();
        }
    }

    /// Have the program `name` finish, if it runs.
    pub fn finish(&self, name: &str) {
        if let Some(program) = self.programs.get(name) {
            // It fails if the program has just ended.
            let _ = program.composition.finish();
        }
    }

    /// Have all programs finish.
    pub fn finish_all(&self) {
        for name in self.programs.keys() {
            self.finish(name);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
    }

    /// The program `name` has ended: what there was of it.
    pub fn remove(&mut self, name: &str) -> Program {
        let program = self.programs.remove(name);
        program.expect("launcher: a program ends once")
    }
}

/// What the threads do: wait for one program after the other.
fn wait_for_each(shared: &Shared) -> ! {
    loop {
        let Waited { name, composition } = shared.started.take(shared.was_started);
        let how = composition.wait();
        drop(composition);
        shared.ended.add(End { name, how });
    }
}
