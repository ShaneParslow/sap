//! What the supervisor has the loader make run (`interfaces/system/loader.capnp`), and
//! what it hears of that.
//!
//! `crate::launch` puts together what a component gets and adds a *load*; the loader
//! takes it (`Loading`), and says when it is done with it (`Running`). In between, the
//! loader builds the component in memory of the component's own account, and has it mapped
//! to fill it. So that memory can't be taken back meanwhile, or the loader would fault,
//! and nothing would start any more. The memory of a component that is stopped while it
//! loads, and of whoever started it if that ends too, waits for the loader (`Ending`).
//! So does the memory of the channel that the loader reads the image on, if there is one:
//! the loader opens it as the component, and hears by it that the component was stopped
//! (`crate::channels`).
//! Once handed over, a component is the supervisor's alone.

use alloc::string::String;
use alloc::vec::Vec;

use sap_interfaces::loader_capnp::loading::{next_params, next_results};
use sap_interfaces::loader_capnp::running::{
    bootstrap_params, bootstrap_results, failed_params, failed_results, hand_over_params,
    hand_over_results,
};
use sap_interfaces::loader_capnp::{StartFailure, run};
use sap_interfaces::rpc;
use sap_rpc::{Exception, Gives, Request};
use sap_rt::abi::rights;
use sap_rt::cnode::WORD;
use sap_rt::endpoint::Give;
use sap_rt::sys::time;
use sap_rt::{notification, println};

use crate::instance::{End, Instance};
use crate::memory::Memory;
use crate::objects::{drop_original, drop_slot, new_badged, new_slot, slot};
use crate::overhead::Given;
use crate::supervisor::{CLIENT_RIGHTS, RUNNING_BADGE, StartError, Supervisor};

/// How many bytes of a bootstrap message an answer has room for.
const BOOTSTRAP_PART: usize = 800;
/// How much of a component's name the loader hears.
const NAME_PART: usize = 64;

/// A component for the loader to make run. Capabilities are named by their slots.
pub struct Load {
    /// What its instance calls it, and the badge on `running`.
    number: u64,
    /// The component's full name.
    component: String,
    /// Whether the loader has it.
    is_taken: bool,
    /// The originals of what the loader gets: the CNode with the component's
    /// capabilities, of which there are `imports` besides the first two and the image's,
    /// and its `Running`.
    capabilities: usize,
    imports: usize,
    has_image: bool,
    running: usize,
    /// The number of the CPU it is to run on.
    cpu: usize,
}

/// The memory of an instance that is gone, which the loader may still have mapped.
pub struct Ending {
    memory: Memory,
    /// The runtime composition it was a member of, by index.
    composed: Option<usize>,
    /// The loads it waits for, by number.
    loads: Vec<u64>,
}

impl Load {
    /// The loader is done with it, or never gets it.
    fn end(&self) {
        drop_original(self.capabilities);
        drop_original(self.running);
    }
}

impl Supervisor {
    /// Have the loader make the component `name` run, with the capabilities in `given`:
    /// the load's number.
    pub fn add_load(&mut self, name: &str, given: Given) -> Result<u64, StartError> {
        let number = self.next_load;
        let running = new_badged(self.endpoint, CLIENT_RIGHTS, RUNNING_BADGE + number)?;

        // The loader names the slots by their numbers alone, as programs do their own.
        let guard = (WORD - given.radix) as u64;
        let capabilities = new_slot().and_then(|at| {
            let made = slot(at).mint_from(slot(given.cnode), rights::ALL, guard);
            made.map(|()| at).map_err(|_| {
                drop_slot(at);
                StartError::OverLimit
            })
        });
        let capabilities = capabilities.inspect_err(|_| drop_original(running))?;

        // Each on the next CPU, whatever they do.
        // TODO: scheduling as something to decide, by whom isn't clear yet
        // (design/kernel.md in sap-docs, on scheduling).
        let cpu = self.next_cpu;
        self.next_cpu = (cpu + 1) % self.cpus;

        self.next_load += 1;
        self.loads.push(Load {
            number,
            component: name.into(),
            is_taken: false,
            capabilities,
            imports: given.imports,
            has_image: given.has_image,
            running,
            cpu,
        });
        notification::signal(self.loader).expect("supervisor: signal the loader");
        Ok(number)
    }

    /// The instance that load `number` is for, by index, if it is still there.
    fn loading(&self, number: u64) -> Option<usize> {
        let mut instances = self.instances.iter();
        instances.position(|place| {
            let load = place.as_ref().and_then(|instance| instance.load);
            load == Some(number)
        })
    }

    /// The loads the loader has for `name`, and for what that started, by number.
    pub fn loads_under(&self, name: &str) -> Vec<u64> {
        let is_under = |component: &str| {
            let rest = component.strip_prefix(name);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let taken = self.loads.iter().filter(|load| load.is_taken);
        taken
            .filter(|load| is_under(&load.component))
            .map(|load| load.number)
            .collect()
    }

    /// Give back `instance`'s memory, once the loader has nothing in it any more.
    pub fn end_memory(&mut self, instance: Instance) {
        // One that the loader hasn't taken, it doesn't get.
        self.loads.retain(|load| {
            let is_dropped = !load.is_taken && Some(load.number) == instance.load;
            if is_dropped {
                load.end();
            }
            !is_dropped
        });

        let loads = self.loads_under(&instance.name);
        if loads.is_empty() {
            instance.memory.end();
        } else {
            self.ending.push(Ending {
                memory: instance.memory,
                composed: instance.composed,
                loads,
            });
        }
    }

    /// Whether the memory of a member of composition `c` is still to be given back.
    pub fn is_ending(&self, c: usize) -> bool {
        let mut ending = self.ending.iter();
        ending.any(|ending| ending.composed == Some(c))
    }

    /// The loader is done with load `number`: `made` is the slot of the capability to
    /// what the component is made of, or says why it isn't running.
    fn finish_load(&mut self, number: u64, made: Result<usize, StartFailure>) {
        let Some(place) = self.loads.iter().position(|load| load.number == number) else {
            return;
        };
        self.loads.remove(place).end();
        self.close_channels_for(number);

        match (self.loading(number), made) {
            (Some(index), made) => self.finish_start(index, made),
            // Stopped meanwhile.
            (None, Ok(parts)) => drop_slot(parts),
            (None, Err(_)) => {}
        }

        // The memory that waited for this.
        self.ending.retain_mut(|ending| {
            ending.loads.retain(|&load| load != number);
            if ending.loads.is_empty() {
                ending.memory.end();
            }
            !ending.loads.is_empty()
        });
        self.answer_waiters();
        self.start_paused();
    }

    /// Instance `index` runs now, made of what the capability in slot `made` leads to, or
    /// it can't.
    fn finish_start(&mut self, index: usize, made: Result<usize, StartFailure>) {
        let instance = self.instances[index].as_mut();
        let instance = instance.expect("supervisor: an instance that was loading");
        instance.load = None;
        match made {
            Ok(parts) => {
                instance.parts = Some(parts);
                instance.started = time();
                println!("supervisor: started {}", instance.name);
            }
            Err(why) => {
                println!("supervisor: {} couldn't be started: {why:?}", instance.name);
                self.end_instance(index, End::NotStarted(why));
            }
        }
    }

    /// Describe load `number`, which the loader takes now, in `run`, with its
    /// capabilities in `gives`.
    fn describe_load(
        &self,
        number: u64,
        mut run: run::Builder,
        gives: &mut Gives,
    ) -> Result<(), StartError> {
        let load = self.loads.iter().find(|load| load.number == number);
        let load = load.ok_or(StartError::BadComponent)?;
        let end = load.component.floor_char_boundary(NAME_PART);
        run.set_name(&load.component[..end]);
        run.give_running(gives, Give::copy(load.running));
        run.give_capabilities(gives, Give::copy(load.capabilities));
        run.set_imports(load.imports as u32);
        run.set_has_image(load.has_image);
        run.set_cpu(load.cpu as u32);

        let index = self.loading(number).ok_or(StartError::BadComponent)?;
        self.instance(index).component.read(|component| {
            run.set_image_hash(component.get_image_hash()?);
            run.set_bootstrap_size(component.get_bootstrap()?.len() as u32);

            let limits = component.get_limits()?;
            run.set_priority(limits.get_priority());
            run.set_max_priority(limits.get_max_priority());

            run.set_format(component.get_format());
            let mut parameters = run.init_parameters();
            parameters.set_as(component.get_parameters())?;
            Ok(())
        })
    }
}

/// The supervisor's `Loading`, for one call.
pub struct Loads<'a>(pub &'a mut Supervisor);

impl rpc::loading::Server for Loads<'_> {
    fn next(
        &mut self,
        _: &Request<'_>,
        _: next_params::Reader<'_>,
        results: next_results::Builder<'_>,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let mut job = results.init_job();
        let Some(load) = self.0.loads.iter_mut().find(|load| !load.is_taken) else {
            job.set_nothing(());
            return Ok(());
        };

        load.is_taken = true;
        let number = load.number;
        let described = self
            .0
            .describe_load(number, job.reborrow().init_run(), gives);
        if described.is_err() {
            // Whoever wants the next one asks again.
            self.0.finish_load(number, Err(StartFailure::Failed));
            return Err(Exception::failed("a description that can't be read"));
        }
        Ok(())
    }
}

/// The `Running` of the load with this number, for one call.
pub struct Loading<'a> {
    pub supervisor: &'a mut Supervisor,
    pub number: u64,
}

impl rpc::running::Server for Loading<'_> {
    fn hand_over(
        &mut self,
        request: &Request<'_>,
        params: hand_over_params::Reader<'_>,
        _: hand_over_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let arrived = params.parts_slot(&request.capabilities());
        let arrived = arrived.ok_or_else(|| Exception::failed("nothing handed over"))?;
        let parts = new_slot()?;
        // One that is gone already was made from an account that has ended.
        let _ = slot(parts).move_from(slot(arrived));
        self.supervisor.finish_load(self.number, Ok(parts));
        Ok(())
    }

    fn failed(
        &mut self,
        _: &Request<'_>,
        params: failed_params::Reader<'_>,
        mut results: failed_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_was_stopped(self.supervisor.loading(self.number).is_none());
        let why = params.get_why().unwrap_or(StartFailure::Failed);
        self.supervisor.finish_load(self.number, Err(why));
        Ok(())
    }

    fn bootstrap(
        &mut self,
        _: &Request<'_>,
        params: bootstrap_params::Reader<'_>,
        mut results: bootstrap_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let index = self.supervisor.loading(self.number);
        let index = index.ok_or_else(|| Exception::failed("it was stopped"))?;
        let from = params.get_offset() as usize;
        self.supervisor
            .instance(index)
            .component
            .read(|component| {
                let bootstrap = component.get_bootstrap()?;
                let rest = bootstrap.get(from..).unwrap_or_default();
                results.set_data(&rest[..rest.len().min(BOOTSTRAP_PART)]);
                Ok(())
            })?;
        Ok(())
    }
}
