//! Instances: running components, from start to end. An instance is a
//! component's process and what the supervisor keeps for it: its memory, its
//! description, and the originals of the capabilities it was given to it.
//!
//! An instance whose component says `restart` is started again when it
//! fails, in the same memory, emptied, and behind the same exports, so its
//! clients' capabilities keep working: a call it died in gets no reply
//! (`NO_REPLY`), and calls after wait for the new process.

use alloc::string::String;

use sap_interfaces::supervisor_capnp::{OnEnd, component, route};
use sap_process::{parent, process_slot};
use sap_rt::abi::fault;
use sap_rt::sys::time;
use sap_rt::{exit, println, slots};

use crate::memory::Memory;
use crate::message::{Kept, text};
use crate::objects::{drop_original, new_badged, slot};
use crate::supervisor::{
    API_BADGE, Answer, CLIENT_RIGHTS, INSTANCE_BADGE, MAX_COMPOSED, OBJECT_SLOTS, StartError,
    Supervisor,
};

/// How many times in a row an instance may fail within a second of
/// starting before the supervisor stops restarting it.
const MAX_RAPID: u32 = 3;

/// A running component.
pub struct Instance {
    /// Its component's name; for a member of a runtime composition, its full
    /// name ("check/helper").
    pub name: String,
    /// Its component, kept to start it again.
    pub component: Kept,
    pub memory: Memory,
    /// The first of its `OBJECT_SLOTS` slots, for the objects the loader
    /// makes.
    pub objects: usize,
    /// The originals of its parent capability, also its fault handler, and
    /// of its capability to the Supervisor interface.
    pub parent_cap: usize,
    pub api: usize,
    pub on_end: OnEnd,
    /// When its process started, and how many times in a row it failed
    /// within a second of starting.
    started: u64,
    rapid: u32,
    /// The runtime composition it is a member of, by index.
    pub composed: Option<usize>,
}

/// How an instance or composition ended for good: the schema's `End`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// It exited with this code.
    Exited(u64),
    /// It faulted, with this label (`sap_abi::fault`).
    Faulted(u64),
    /// It was stopped.
    Stopped,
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

    /// An index no instance has.
    pub fn free_instance(&self) -> Result<usize, StartError> {
        let free = self.instances.iter().position(Option::is_none);
        free.ok_or(StartError::Full)
    }

    /// Start `component`, one of the supervisor's own composition, whose
    /// exports exist already.
    pub fn start(&mut self, component: component::Reader) -> Result<(), StartError> {
        let name = text(component.get_name())?.into();
        if component.get_on_end()? == OnEnd::Restart {
            // A moved capability would be gone for the next instance.
            for route in component.get_imports()? {
                if let Ok(route::Held(Ok(held))) = route.which()
                    && held.get_move()
                {
                    return Err(StartError::BadComponent);
                }
            }
        }

        let index = self.free_instance()?;
        let memory = Memory::new(process_slot::ACCOUNT, component.get_limits()?)?;
        self.create(index, name, component, memory, None)
    }

    /// Make and start instance `index`, of `component`, named `name`, in
    /// `memory`; a member of runtime composition `composed`, if any. If it
    /// can't be, the memory is given back.
    pub fn create(
        &mut self,
        index: usize,
        name: String,
        component: component::Reader,
        memory: Memory,
        composed: Option<usize>,
    ) -> Result<(), StartError> {
        let (Ok(kept), Ok(on_end)) = (Kept::new(component), component.get_on_end()) else {
            memory.end();
            return Err(StartError::BadComponent);
        };

        // It gives capabilities in some calls on both, and gets some back.
        let parent_cap = new_badged(self.endpoint, CLIENT_RIGHTS, INSTANCE_BADGE + index);
        let api = new_badged(self.endpoint, CLIENT_RIGHTS, API_BADGE + index);
        let objects = slots::alloc_range(OBJECT_SLOTS);
        let (Ok(parent_cap), Ok(api), Some(objects)) = (parent_cap, api, objects) else {
            for cap in [parent_cap, api].into_iter().flatten() {
                drop_original(cap);
            }
            if let Some(objects) = objects {
                slots::free_range(objects, OBJECT_SLOTS);
            }
            memory.end();
            return Err(StartError::Full);
        };

        let instance = Instance {
            name,
            component: kept,
            memory,
            objects,
            parent_cap,
            api,
            on_end,
            started: time(),
            rapid: 0,
            composed,
        };
        if let Err(error) = self.launch(component, &instance) {
            self.destroy(instance);
            return Err(error);
        }
        self.instances[index] = Some(instance);
        Ok(())
    }

    /// Handle a message from instance `index` on its parent capability, with
    /// `caps` capabilities in the receive window: a question about a client of
    /// its exports or about a capability, a request about a channel, its exit,
    /// or a fault. The last two end the instance, or restart it if it failed
    /// and its component says so.
    pub fn serve_parent(
        &mut self,
        index: usize,
        label: usize,
        words: &[usize],
        caps: usize,
    ) -> Answer {
        let first = words.first().copied().unwrap_or(0);
        let name = &self.instance(index).name;
        let (success, end) = match label {
            parent::CLIENT => return self.name_client(index, first),
            parent::OPEN_CHANNEL => return self.open_channel(index, caps),
            parent::ACCEPT_CHANNEL => return self.accept_channel(index, first),
            parent::CLOSE_CHANNEL => return self.close_channel(index, first),
            parent::INTERFACE => return self.own_interface(caps),

            parent::EXIT => {
                if first == 0 {
                    println!("supervisor: {name} exited successfully");
                } else {
                    println!("supervisor: {name} exited with code {first}");
                }
                (first == 0, End::Exited(first as u64))
            }

            fault::VM | fault::USER_EXCEPTION if words.len() >= fault::LENGTH => {
                println!(
                    "supervisor: {name} faulted at pc {:#x}, address {:#x}, cause {}",
                    words[fault::PC],
                    words[fault::ADDRESS],
                    words[fault::CAUSE]
                );
                (false, End::Faulted(label as u64))
            }

            _ => {
                println!("supervisor: ignored a message from an instance with label {label}");
                return Answer::Nothing;
            }
        };

        let instance = self.instance(index);
        match instance.on_end {
            OnEnd::Restart if !success => self.restart(index, end),

            // The end of the supervisor's own composition, and so its own.
            OnEnd::EndComposition if instance.composed.is_none() => {
                self.finish(index, end);
                exit(!success as usize)
            }

            OnEnd::Forget | OnEnd::Restart | OnEnd::EndComposition => self.finish(index, end),
        }
        Answer::Nothing
    }

    /// Start instance `index` again after it failed, as `end`, unless it
    /// keeps failing: more than `MAX_RAPID` times in a row within a second
    /// of starting.
    /// TODO: back off between restarts, once the supervisor can wait with
    /// a timeout (kernel timeouts or a timer service).
    fn restart(&mut self, index: usize, end: End) {
        // What it started goes with it: its account's children do.
        self.stop_started_by(index);
        let name = self.instance(index).name.clone();
        self.close_channels_of(&name, true);
        let mut instance = self.instances[index]
            .take()
            .expect("supervisor: no such instance");

        let now = time();
        instance.rapid = if now - instance.started < self.parent.timer_hz {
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
            self.finish(index, end);
            return;
        }

        println!("supervisor: restarting {}", instance.name);
        let result = instance.component.read(|component| {
            self.reset(component, &instance)?;
            self.launch(component, &instance)
        });
        instance.started = now;
        self.instances[index] = Some(instance);
        if let Err(error) = result {
            println!("supervisor: restarting instance {index} failed: {error:?}");
            self.finish(index, end);
        }
    }

    /// Destroy `instance`'s process and cut off the capabilities it had to
    /// the supervisor, keeping what a new process of `component` needs: its memory
    /// (emptied), the originals of those capabilities, and its exports.
    fn reset(
        &mut self,
        component: component::Reader,
        instance: &Instance,
    ) -> Result<(), StartError> {
        instance.memory.empty(component.get_limits()?)?;
        for original in [instance.parent_cap, instance.api] {
            let _ = slot(original).revoke();
        }
        for object in instance.objects..instance.objects + OBJECT_SLOTS {
            let _ = slot(object).delete();
        }
        self.clients.retain(|c| c.component != instance.name);
        Ok(())
    }

    /// Destroy instance `index`, which ended for good as `end`, with every
    /// composition it started. If it belongs to a runtime composition, that
    /// ends too when the instance's end says so or it was the last member
    /// running.
    fn finish(&mut self, index: usize, end: End) {
        self.stop_started_by(index);
        let Some(instance) = self.instances[index].take() else {
            return;
        };
        self.close_channels_of(&instance.name, false);
        let composed = instance.composed;
        let ends_composition = instance.on_end == OnEnd::EndComposition;
        self.destroy(instance);

        let Some(c) = composed else {
            return;
        };
        let mut others = self.instances.iter().flatten();
        let running = others.any(|other| other.composed == Some(c));
        let pending = self.composed[c]
            .as_ref()
            .is_some_and(|composed| !composed.pending.is_empty());
        if ends_composition || (!running && !pending) {
            self.end_composed(c, end, true);
        }
    }

    /// End every runtime composition instance `index` started, and forget
    /// those that ended: nobody is left to wait for them.
    pub fn stop_started_by(&mut self, index: usize) {
        for c in 0..MAX_COMPOSED {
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
    /// client of exports.
    pub fn destroy(&mut self, instance: Instance) {
        instance.memory.end();
        for original in [instance.parent_cap, instance.api] {
            drop_original(original);
        }
        slots::free_range(instance.objects, OBJECT_SLOTS);
        self.clients.retain(|c| c.component != instance.name);
    }
}
