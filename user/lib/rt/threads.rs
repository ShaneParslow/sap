//! Threads besides the one that a program starts with, in the same address space and
//! with the same capabilities. A program that serves others stays able to while another
//! thread of it waits for something.
//!
//! They share the heap, the slots and the log, which have locks of their own. What else
//! they share goes through `sync::Mutex` or `queue::Queue`.

use alloc::boxed::Box;

use sap_process::process_slot;
use sap_sys::abi::{object, reg, rights};
use sap_sys::address::mapped;
use sap_sys::{sys, tcb, untyped};

use crate::account;
use crate::addresses::Addresses;
use crate::mapping;
use crate::slots::{self, slot};

const PAGE: usize = 4096;

/// What a thread runs. It never returns.
pub type Run = Box<dyn FnOnce() -> ! + Send>;

/// Why there is no thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Account(account::Error),
    /// There are no more slots.
    NoSlot,
    Kernel(sys::Error),
}

impl From<account::Error> for Error {
    fn from(error: account::Error) -> Self {
        Error::Account(error)
    }
}

impl From<sys::Error> for Error {
    fn from(error: sys::Error) -> Self {
        Error::Kernel(error)
    }
}

/// Starts threads.
///
/// TODO: threads that end, once a program has some that aren't for as long as it runs.
pub struct Threads {
    /// How many there are.
    started: usize,
    /// How large each stack is.
    stack_pages: usize,
    priority: usize,
}

impl Threads {
    /// None yet. Each has a stack of `stack_pages` pages, and runs with `priority`, which
    /// may be no higher than the `maxPriority` of the program's limits.
    pub const fn new(stack_pages: usize, priority: usize) -> Self {
        Threads {
            started: 0,
            stack_pages,
            priority,
        }
    }

    /// How many were started.
    pub fn started(&self) -> usize {
        self.started
    }

    /// Start one that does `run`, on the CPU of the thread that calls this. What it takes
    /// comes from the program's account.
    pub fn start(&mut self, run: Run) -> Result<(), Error> {
        self.start_placed(run, None)
    }

    /// The same on the CPU with the number `cpu`, below the startup record's `cpus`.
    pub fn start_on(&mut self, cpu: usize, run: Run) -> Result<(), Error> {
        self.start_placed(run, Some(cpu))
    }

    /// `start_on`, or `start` if there is no `cpu`.
    fn start_placed(&mut self, run: Run, cpu: Option<usize>) -> Result<(), Error> {
        let frames = self.stack_pages + 1;
        // An address that nothing is mapped at is below the stack, and below the IPC
        // buffer after it.
        let place = Addresses::new(self.stack_pages + 3)?;
        // The memory, the thread, and the frames.
        let first = slots::alloc_range(2 + frames).ok_or(Error::NoSlot)?;

        // One more page has room for the thread itself.
        let size_bits = ((frames + 1) * PAGE).next_power_of_two().trailing_zeros() as u8;
        let chunk = account::allocate(process_slot::ACCOUNT, size_bits, slot(first));
        let chunk = chunk.inspect_err(|_| slots::free_range(first, 2 + frames))?;

        let made = self.start_in(first, frames, &place, run, cpu);
        match made {
            Ok(()) => {
                // It runs for as long as the program, on this stack.
                core::mem::forget(place);
                self.started += 1;
            }
            Err(_) => {
                // All that was made goes with its memory.
                let _ = account::release(process_slot::ACCOUNT, chunk.id);
                slots::free_range(first, 2 + frames);
            }
        }
        made
    }

    /// Start one in the memory in slot `first`, using the empty ones after it, with its
    /// stack at `place`, on `cpu` if that is given.
    fn start_in(
        &self,
        first: usize,
        frames: usize,
        place: &Addresses,
        run: Run,
        cpu: Option<usize>,
    ) -> Result<(), Error> {
        let thread = first + 1;
        let stack = first + 2;
        let buffer = stack + self.stack_pages;
        untyped::retype(first, object::FRAME_4K, 0, slot(stack), frames)?;
        untyped::retype(first, object::TCB, 0, slot(thread), 1)?;

        let read_write = rights::READ | rights::WRITE;
        for page in 0..self.stack_pages {
            mapping::map(stack + page, place.page(1 + page), read_write)?;
        }
        let stack_top = place.page(1 + self.stack_pages);
        let buffer_at = place.page(2 + self.stack_pages);
        mapping::map(buffer, buffer_at, read_write)?;

        let (cnode, vspace) = (process_slot::CNODE, process_slot::VSPACE);
        tcb::configure(thread, cnode, vspace, Some((buffer, buffer_at)))?;
        tcb::set_priority(thread, process_slot::TCB, self.priority)?;
        if let Some(cpu) = cpu {
            tcb::set_cpu(thread, cpu)?;
        }
        // As for the first one: the program ends if it fails.
        tcb::set_fault_handler(thread, Some(process_slot::PARENT))?;

        // `enter` takes it back.
        let run = Box::into_raw(Box::new(run));
        let mut registers = [0; reg::COUNT];
        registers[reg::PC] = (enter as *const ()).addr();
        registers[reg::SP] = stack_top;
        registers[reg::TP] = buffer_at;
        registers[reg::A0] = run.expose_provenance();
        tcb::write_registers(thread, true, &registers).map_err(|error| {
            // SAFETY: made above, and the thread doesn't run.
            drop(unsafe { Box::from_raw(run) });
            error.into()
        })
    }
}

/// Where a thread starts: `run` is the address of the box with what it runs.
extern "C" fn enter(run: usize) -> ! {
    // SAFETY: `start_in` made it from a box, for this thread alone.
    let run = unsafe { Box::from_raw(mapped::<Run>(run)) };
    run()
}
