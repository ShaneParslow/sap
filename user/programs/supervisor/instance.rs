//! Instances: running components, from start to end. An instance is a
//! component's process and what the supervisor keeps for it: its memory, its
//! description, and the originals of the capabilities it was given to it.
//!
//! An instance whose component says `restart` is started again when it
//! fails, in the same memory, emptied, and behind the same exports, so its
//! clients' capabilities keep working: a call it died in gets no reply
//! (`NO_REPLY`), and calls after wait for the new process. One that keeps failing
//! is started again later each time (`Pause`), and in the end not any more. One that
//! couldn't be started isn't: it would fail in the same way.

use alloc::string::String;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::loader_capnp::StartFailure;
use sap_interfaces::supervisor_capnp::{OnEnd, component, end, route};
use sap_process::{parent, process_slot};
use sap_rt::abi::fault;
use sap_rt::abi::syscall::halt;
use sap_rt::sys::time;
use sap_rt::{exit, println};

use crate::compose::Scope;
use crate::launch::routes;
use crate::memory::Memory;
use crate::message::{Kept, text};
use crate::objects::{drop_original, drop_slot, free_place, new_badged, slot};
use crate::serve::{REFUSED, Reply};
use crate::supervisor::{API_BADGE, CLIENT_RIGHTS, INSTANCE_BADGE, StartError, Supervisor};

/// How many times in a row an instance may fail within a second of
/// starting before the supervisor stops restarting it.
const MAX_RAPID: u32 = 6;

/// The second time in a row and later, it starts again after a while, which is
/// this long at first, in fractions of a second, and twice as long each time. That
/// is about a second and a half in all, for something it needs to be there again.
const WAITS_PER_SECOND: u64 = 20;

/// The index of the loader.
pub const LOADER: usize = 0;

/// A running component.
pub struct Instance {
    /// Its component's name; for a member of a runtime composition, its full
    /// name ("check/helper").
    pub name: String,
    /// Its component, kept to start it again.
    pub component: Kept,
    pub memory: Memory,
    /// The originals of its parent capability, also its fault handler, and
    /// of its capability to the Supervisor interface.
    pub parent_cap: usize,
    pub api: usize,
    pub on_end: OnEnd,
    /// Its number for the loader, until that has made it run (`crate::loads`), and then
    /// the capability to what it is made of.
    pub load: Option<u64>,
    pub parts: Option<usize>,
    /// When it last started, and how many times in a row it failed within a second of
    /// that.
    pub started: u64,
    rapid: u32,
    /// Set while it has no process, between failing and starting again.
    pause: Option<Pause>,
    /// The runtime composition it is a member of, by index.
    pub composed: Option<usize>,
    /// Whether it was asked to finish (`crate::finish`): it isn't started again.
    pub is_asked: bool,
}

/// An instance's wait to be started again.
#[derive(Clone, Copy)]
struct Pause {
    /// When it is over.
    until: u64,
    /// How the instance failed.
    end: End,
    /// Whether its memory is empty: not while the loader builds something that it had
    /// started, which is in there.
    is_emptied: bool,
}

/// How an instance or composition ended for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// It exited with this code.
    Exited(u64),
    /// It faulted, with this label (`sap_abi::fault`).
    Faulted(u64),
    /// It was stopped.
    Stopped,
    /// It never ran.
    NotStarted(StartFailure),
}

impl End {
    /// Write it into a message, as the schema's `End`.
    pub fn write(self, mut to: end::Builder) {
        match self {
            End::Exited(code) => to.set_exited(code),
            End::Faulted(label) => to.set_faulted(label),
            End::Stopped => to.set_stopped(()),
            End::NotStarted(why) => to.set_not_started(why),
        }
    }
}

impl Supervisor {
    /// Whether instance `index` exists.
    pub fn is_running(&self, index: usize) -> bool {
        self.instances.get(index).is_some_and(Option::is_some)
    }

    /// Instance `index`, which must exist.
    pub fn instance(&self, index: usize) -> &Instance {
        self.instances[index]
            .as_ref()
            .expect("supervisor: no such instance")
    }

    /// Start `component`, one of the supervisor's own composition, whose
    /// exports exist already.
    pub fn start(&mut self, component: component::Reader) -> Result<(), StartError> {
        let name = text(component.get_name())?.into();
        if component.get_on_end()? == OnEnd::Restart {
            // A moved capability would be gone for the next instance.
            for route in routes(component)? {
                if let Ok(route::Held(Ok(held))) = route.which()
                    && held.get_move()
                {
                    return Err(StartError::BadComponent);
                }
            }
        }

        let index = free_place(&mut self.instances);
        let memory = Memory::new(process_slot::ACCOUNT, component.get_limits()?)?;
        self.create(index, name, component, memory, None)
    }

    /// Make instance `index`, of `component`, named `name`, in `memory`, and have it
    /// started; a member of runtime composition `composed`, if any. If it can't be, the
    /// memory is given back.
    pub fn create(
        &mut self,
        index: usize,
        name: String,
        component: component::Reader,
        memory: Memory,
        composed: Option<usize>,
    ) -> Result<(), StartError> {
        let mut instance = self.new_instance(index, name, component, memory, composed)?;
        match self.launch(component, &instance) {
            Ok(load) => {
                instance.load = Some(load);
                self.instances[index] = Some(instance);
                Ok(())
            }
            Err(error) => {
                self.destroy(instance);
                Err(error)
            }
        }
    }

    /// The loader as instance `LOADER`, which whoever started the supervisor started too, in
    /// `memory`. The supervisor's composition ends with it: nothing could be started.
    pub fn adopt_loader(&mut self, memory: Memory) -> Result<(), StartError> {
        const NAME: &str = "loader";
        let mut space = [0; 32];
        let mut allocator = SingleSegmentAllocator::new(sap_ring::as_bytes_mut(&mut space));
        let mut message = Builder::new(&mut allocator);
        let mut loader: component::Builder = message.init_root();
        loader.set_name(NAME);
        loader.set_on_end(OnEnd::EndComposition);
        let loader = loader.into_reader();

        let index = free_place(&mut self.instances);
        assert_eq!(index, LOADER, "supervisor: the loader comes first");
        self.add_own(loader)?;
        let instance = self.new_instance(index, NAME.into(), loader, memory, None)?;
        self.instances[index] = Some(instance);
        Ok(())
    }

    /// Instance `index`, without anything that runs yet, as `create` describes it.
    fn new_instance(
        &mut self,
        index: usize,
        name: String,
        component: component::Reader,
        memory: Memory,
        composed: Option<usize>,
    ) -> Result<Instance, StartError> {
        let (Ok(kept), Ok(on_end)) = (Kept::new(component), component.get_on_end()) else {
            memory.end();
            return Err(StartError::BadComponent);
        };

        // It gives capabilities in some calls on both, and gets some back.
        let parent_cap = new_badged(self.endpoint, CLIENT_RIGHTS, INSTANCE_BADGE + index as u64);
        let api = new_badged(self.endpoint, CLIENT_RIGHTS, API_BADGE + index as u64);
        let (Ok(parent_cap), Ok(api)) = (parent_cap, api) else {
            for cap in [parent_cap, api].into_iter().flatten() {
                drop_original(cap);
            }
            memory.end();
            return Err(StartError::Full);
        };

        Ok(Instance {
            name,
            component: kept,
            memory,
            parent_cap,
            api,
            on_end,
            load: None,
            parts: None,
            started: time(),
            rapid: 0,
            pause: None,
            composed,
            is_asked: false,
        })
    }

    /// Handle a message from instance `index` on its parent capability, with
    /// `caps` capabilities in the receive window: a question about a client of
    /// its exports or about a capability, a request about a channel or for its
    /// notification, its exit, or a fault. The last two end the instance, or
    /// restart it if it failed and its component says so. They are refused, as what it
    /// doesn't know: the sender is gone, or a thread that faulted stays stopped.
    pub fn serve_parent(
        &mut self,
        index: usize,
        label: usize,
        words: &[u64],
        caps: usize,
    ) -> Reply {
        let first = words.first().copied().unwrap_or(0);
        let name = &self.instance(index).name;
        let end = match label {
            parent::CLIENT => return self.name_client(index, first),
            parent::OPEN_CHANNEL => return self.open_channel(index, first, caps),
            parent::TAKE_END => return self.take_end(index, first),
            parent::NEXT_CHANNEL => return self.next_channel(index),
            parent::ACCEPT_CHANNEL => return self.accept_channel(index, first),
            parent::TAKE_BUFFER => return self.take_buffer(index, first),
            parent::CLOSE_CHANNEL => return self.close_channel(index, first),
            parent::INTERFACE => return self.own_interface(caps),
            parent::NOTIFICATION => return self.give_notification(index),

            parent::EXIT => {
                if first == 0 {
                    println!("supervisor: {name} exited successfully");
                } else {
                    println!("supervisor: {name} exited with code {first}");
                }
                End::Exited(first)
            }

            fault::VM | fault::USER_EXCEPTION if words.len() >= fault::LENGTH => {
                println!(
                    "supervisor: {name} faulted at pc {:#x}, address {:#x}, cause {}",
                    words[fault::PC],
                    words[fault::ADDRESS],
                    words[fault::CAUSE]
                );
                End::Faulted(label as u64)
            }

            _ => {
                println!("supervisor: ignored a message from an instance with label {label}");
                return Reply::label(REFUSED);
            }
        };

        let instance = self.instance(index);
        let is_to_run = instance.on_end == OnEnd::Restart && !instance.is_asked;
        if is_to_run && end != End::Exited(0) {
            self.restart(index, end);
        } else {
            self.end_instance(index, end);
        }
        Reply::label(REFUSED)
    }

    /// Instance `index` has ended for good, as `end`. With one that ends the supervisor's
    /// own composition, so has the supervisor. If its composition is finishing, others may
    /// be next, and nothing but the loader's end ends it before them.
    pub fn end_instance(&mut self, index: usize, end: End) {
        let instance = self.instance(index);
        let scope = Scope::of(instance);
        let is_last = instance.on_end == OnEnd::EndComposition && scope == Scope::Root;
        self.remove(index, end);
        if is_last {
            self.main_end.get_or_insert(end);
            if !self.is_finishing || index == LOADER {
                self.exit();
            }
        }
        self.ask_next(scope);
    }

    /// Exit, as the supervisor's own composition has ended, with what the root task is to do
    /// with the machine (`halt`): start it again if somebody asked for that; or else turn it
    /// off, and say whether one of those whose end ends the composition failed.
    pub fn exit(&self) -> ! {
        let is_good = matches!(self.main_end, None | Some(End::Exited(0) | End::Stopped));
        exit(match is_good {
            _ if self.restarts => halt::RESTART,
            true => halt::SUCCESS,
            false => halt::FAILURE,
        })
    }

    /// Start instance `index` again after it failed, as `end`: at once the first
    /// time, and later each time it failed within a second of starting. Not after
    /// more than `MAX_RAPID` times in a row.
    fn restart(&mut self, index: usize, end: End) {
        // What it started goes with it: its account's children do.
        self.stop_started_by(index);
        let name = self.instance(index).name.clone();
        self.close_channels_of(&name, true);
        let mut instance = self.instances[index]
            .take()
            .expect("supervisor: no such instance");

        let now = time();
        instance.rapid = if now - instance.started < self.timer_hz {
            instance.rapid + 1
        } else {
            0
        };
        if instance.rapid > MAX_RAPID {
            println!(
                "supervisor: {} keeps failing; not restarting it",
                instance.name
            );
            self.instances[index] = Some(instance);
            self.end_instance(index, end);
            return;
        }

        let wait = match instance.rapid {
            0 | 1 => 0,
            times => (self.timer_hz / WAITS_PER_SECOND) << (times - 2),
        };
        instance.pause = Some(Pause {
            until: now + wait,
            end,
            is_emptied: false,
        });
        self.instances[index] = Some(instance);
        self.start_paused();
    }

    /// Start every instance again whose wait for that is over, and have the
    /// supervisor's timer signal when the next one's is. Nothing of a process is left
    /// while its instance waits.
    pub fn start_paused(&mut self) {
        for index in 0..self.instances.len() {
            self.empty_paused(index);
            let paused = self.instances[index].take_if(|instance| {
                let pause = instance.pause.as_ref();
                pause.is_some_and(|pause| pause.is_emptied && pause.until <= time())
            });
            if let Some(instance) = paused {
                self.start_again(index, instance);
            }
        }

        // One that isn't emptied yet waits for the loader.
        let instances = self.instances.iter().flatten();
        let pauses = instances.filter_map(|instance| instance.pause);
        let pauses = pauses.filter(|pause| pause.is_emptied);
        if let Some(until) = pauses.map(|pause| pause.until).min() {
            let set = self.alarm.signal_by(until);
            set.expect("supervisor: its timer");
        }
    }

    /// Empty the memory of instance `index` if it waits to be started again and the
    /// loader has nothing in there any more.
    fn empty_paused(&mut self, index: usize) {
        let is_ready = self.instances[index].as_ref().is_some_and(|instance| {
            let pause = instance.pause.as_ref();
            pause.is_some_and(|pause| !pause.is_emptied)
                && self.loads_under(&instance.name).is_empty()
        });
        if !is_ready {
            return;
        }
        let instance = self.instances[index].take();
        let mut instance = instance.expect("supervisor: it was just there");

        let reset = self.reset(&mut instance);
        let pause = instance.pause.as_mut().expect("supervisor: it is paused");
        pause.is_emptied = true;
        let end = pause.end;
        self.instances[index] = Some(instance);
        if let Err(error) = reset {
            println!("supervisor: restarting instance {index} failed: {error:?}");
            self.end_instance(index, end);
        }
    }

    /// Start `instance`, whose index is `index` and whose wait is over, again.
    fn start_again(&mut self, index: usize, mut instance: Instance) {
        println!("supervisor: restarting {}", instance.name);
        let pause = instance.pause.take();
        let started = instance
            .component
            .read(|component| self.launch(component, &instance));
        instance.load = started.ok();
        self.instances[index] = Some(instance);

        if let Err(error) = started
            && let Some(Pause { end, .. }) = pause
        {
            println!("supervisor: restarting instance {index} failed: {error:?}");
            self.end_instance(index, end);
        }
    }

    /// Destroy `instance`'s process and cut off the capabilities it had to
    /// the supervisor, keeping what a new process of its component needs: its memory
    /// (emptied), the originals of those capabilities, and its exports.
    fn reset(&mut self, instance: &mut Instance) -> Result<(), StartError> {
        let Instance {
            memory, component, ..
        } = &*instance;
        component.read(|component| memory.empty(component.get_limits()?))?;
        if let Some(parts) = instance.parts.take() {
            drop_slot(parts);
        }
        for original in [instance.parent_cap, instance.api] {
            let _ = slot(original).revoke();
        }
        self.clients.retain(|c| c.component != instance.name);
        Ok(())
    }

    /// Destroy instance `index`, which ended for good as `end`, with every
    /// composition it started. If it belongs to a runtime composition, that
    /// ends too when it was the last member running, or the instance's end says so; not
    /// before the last one if the composition is finishing.
    pub fn remove(&mut self, index: usize, end: End) {
        self.stop_started_by(index);
        let Some(instance) = self.instances[index].take() else {
            return;
        };
        self.close_channels_of(&instance.name, false);
        let composed = instance.composed;
        let ends_composition = instance.on_end == OnEnd::EndComposition;
        let name = instance.name.clone();
        self.destroy(instance);

        // Nobody will answer on its exports: calls on them fail from now on, instead of
        // waiting.
        self.forget_exports(core::slice::from_ref(&name));

        let Some(c) = composed else {
            return;
        };
        let mut others = self.instances.iter().flatten();
        let running = others.any(|other| other.composed == Some(c));
        let Some(composed) = &mut self.composed[c] else {
            return;
        };
        if ends_composition {
            composed.main_end.get_or_insert(end);
        }

        let is_over = !running && composed.pending.is_empty();
        if is_over || (ends_composition && !composed.is_finishing) {
            let end = composed.main_end.unwrap_or(end);
            self.end_composed(c, end, true);
        }
    }

    /// End every runtime composition instance `index` started, and forget
    /// those that ended: nobody is left to wait for them.
    pub fn stop_started_by(&mut self, index: usize) {
        for c in 0..self.composed.len() {
            let started = self.composed[c]
                .as_ref()
                .is_some_and(|composed| composed.caller == index);
            if started {
                self.end_composed(c, End::Stopped, false);
            }
        }
    }

    /// Destroy `instance`: its memory, with every object made from it, the
    /// capabilities it had to the supervisor, and the capabilities made for it as a
    /// client of exports. What it started was stopped before. The memory is back a
    /// little later if the loader has something in there (`crate::loads`).
    pub fn destroy(&mut self, instance: Instance) {
        self.clients.retain(|c| c.component != instance.name);
        for original in [instance.parent_cap, instance.api] {
            drop_original(original);
        }
        if let Some(parts) = instance.parts {
            drop_slot(parts);
        }
        self.end_memory(instance);
    }
}
