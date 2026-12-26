//! What each CPU has for itself: the stack the kernel runs on there, its scheduler and
//! its clock. Everything else in the kernel is one for the whole machine.
//!
//! A CPU finds its own `Cpu` in a register that the kernel keeps for this
//! (`crate::arch::this_cpu`). The entry code uses it too, to get to the stack.
//!
//! The machine starts with one CPU, which starts the others (`start_others`) before there
//! are any programs. Those that came are in a list, for good.
//!
//! A CPU gets another's attention by interrupting it (`nudge`): that then looks again at
//! what it should do.

use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use sap_sync::Presence;

use crate::arch;
use crate::boot::BootInfo;
use crate::clock::{self, Clock};
use crate::mm::{BootAllocator, PAGE_SIZE};
use crate::sched::{self, Scheduler};

/// How large the stacks are of the CPUs that the boot CPU starts, whose own is in the
/// kernel's image.
///
/// TODO: a page that isn't mapped below every stack, that one's too.
const STACK_SIZE: usize = 64 << 10;

/// How long the boot CPU waits for another to come.
const START_MICROS: u64 = 1_000_000;

/// One CPU's own. The other CPUs may look at it, so all of it is atomic or has a lock.
#[repr(C)]
pub struct Cpu {
    /// The end of its kernel stack, from where it grows down. The stack holds nothing
    /// between two entries into the kernel, so each starts there. First, as the entry code
    /// can only reach a little way into this.
    stack_top: *const u8,
    /// What the machine calls it: the hart id on RISC-V. The boot CPU's is set at boot.
    id: AtomicUsize,
    /// How far it is with starting: one of `STARTING`, `CAME` and `GIVEN_UP`.
    stage: AtomicU32,
    /// The next in the list of all, or null.
    next: AtomicPtr<Cpu>,
    /// Which thread it runs, and which are waiting to.
    pub scheduler: Scheduler,
    /// The address space that is active on it (`crate::vspace`).
    pub active_space: AtomicUsize,
    /// When its timer interrupts next, and why.
    pub clock: Clock,
    /// How often long operations have looked whether to stop (`crate::preempt`).
    pub preemption_checks: AtomicUsize,
    /// Whether it is in the kernel, where it may hold what it looked up. Not while it
    /// runs a thread, sleeps, or waits for the lock on capabilities
    /// (`crate::slots::Writer`).
    pub presence: Presence,
    /// The ranks of the locks it has, a bit for each, in debug builds (`crate::lock`).
    pub locks_held: AtomicU32,
    /// Whether it panicked, and takes no more locks.
    pub has_panicked: AtomicBool,
}

/// Nothing was heard from it yet.
const STARTING: u32 = 0;
/// It runs the kernel.
#[cfg_attr(target_arch = "arm", expect(dead_code))] // TODO: the same on Arm (step 8).
const CAME: u32 = 1;
/// It took too long, and isn't used.
const GIVEN_UP: u32 = 2;

/// Where the entry code finds the stack.
pub const STACK_TOP: usize = offset_of!(Cpu, stack_top);

// SAFETY: the stack's address is only a number to other CPUs, and the rest is `Sync`.
unsafe impl Sync for Cpu {}

unsafe extern "C" {
    /// The end of the stack that the linker script has room for.
    static __boot_stack_top: u8;
}

/// The one that the machine starts with, and the first in the list of all.
static BOOT: Cpu = Cpu::new(&raw const __boot_stack_top, 0);

/// The one that panicked first, or null.
static PANICKED: AtomicPtr<Cpu> = AtomicPtr::new(ptr::null_mut());

impl Cpu {
    /// The one that the machine calls `id`, whose stack ends at `stack_top`.
    const fn new(stack_top: *const u8, id: usize) -> Cpu {
        Cpu {
            stack_top,
            id: AtomicUsize::new(id),
            stage: AtomicU32::new(STARTING),
            next: AtomicPtr::new(ptr::null_mut()),
            scheduler: Scheduler::new(),
            active_space: AtomicUsize::new(0),
            clock: Clock::new(),
            preemption_checks: AtomicUsize::new(0),
            presence: Presence::new(),
            locks_held: AtomicU32::new(0),
            has_panicked: AtomicBool::new(false),
        }
    }

    /// What the machine calls it.
    pub fn id(&self) -> usize {
        self.id.load(Ordering::Relaxed)
    }
}

/// Have the CPU that boots, which the machine calls `id`, know its `Cpu`. Call before
/// anything else: most of the kernel uses it.
pub fn init(id: usize) {
    crate::arch::set_this_cpu(&BOOT);
    BOOT.id.store(id, Ordering::Relaxed);
    BOOT.presence.enter();
}

/// Start all the machine's other CPUs that the kernel can use, one after another, and wait
/// until each came. Call on the boot CPU, before there are any programs.
pub fn start_others(boot: &BootInfo, alloc: &mut BootAllocator) {
    let Some(tree) = boot.devicetree else {
        return;
    };
    let tree = crate::devicetree::open(tree.start);

    let mut last = this();
    for id in crate::devicetree::usable_cpus(&tree).filter(|&id| id != this().id()) {
        let cpu = create(id, alloc);
        if !arch::start_cpu(cpu) || !comes(cpu) {
            crate::warn!("cpu {id} didn't start, and isn't used");
            continue;
        }
        let next = ptr::from_ref(cpu).cast_mut();
        last.next.store(next, Ordering::Release);
        last = cpu;
    }
    crate::info!("cpus: {} in use", all().count());
}

/// Make the `Cpu` for the one that the machine calls `id`, with its stack.
fn create(id: usize, alloc: &mut BootAllocator) -> &'static Cpu {
    let pages = (STACK_SIZE + size_of::<Cpu>()).div_ceil(PAGE_SIZE);
    let stack = arch::phys_to_virt(alloc.alloc_contiguous(pages)) as *mut u8;
    let stack_top = stack.wrapping_add(STACK_SIZE);
    let cpu = stack_top as *mut Cpu;
    // SAFETY: memory just allocated for it, for good, large enough and aligned to a page,
    // which nothing else refers to.
    unsafe {
        cpu.write(Cpu::new(stack_top, id));
        &*cpu
    }
}

/// Wait until `cpu`, which was started, says that it came. Returns false if it takes too
/// long: then it stops for good if it still comes.
fn comes(cpu: &Cpu) -> bool {
    let start = clock::now();
    while cpu.stage.load(Ordering::Acquire) == STARTING {
        if clock::to_micros(clock::now() - start) > START_MICROS {
            return cpu.change_stage(GIVEN_UP).is_err();
        }
        core::hint::spin_loop();
    }
    true
}

impl Cpu {
    /// Go from `STARTING` to `stage`, or fail if the CPU isn't there any more.
    fn change_stage(&self, stage: u32) -> Result<u32, u32> {
        let (before, after) = (Ordering::AcqRel, Ordering::Acquire);
        self.stage.compare_exchange(STARTING, stage, before, after)
    }
}

/// What a CPU does that the boot CPU started, once it is set up as that one is (called by
/// the architecture's code): say so, and run threads.
#[cfg_attr(target_arch = "arm", expect(dead_code))] // TODO: the same on Arm (step 8).
pub fn run_started() -> ! {
    let cpu = this();
    enter();
    clock::start(crate::TICK_HZ);
    if cpu.change_stage(CAME).is_err() {
        // The boot CPU went on without it.
        arch::halt();
    }
    sched::run()
}

/// The CPU that this runs on.
pub fn this() -> &'static Cpu {
    crate::arch::this_cpu()
}

/// All CPUs that run the kernel, the boot CPU first.
pub fn all() -> impl Iterator<Item = &'static Cpu> {
    core::iter::successors(Some(&BOOT), |cpu| {
        let next = cpu.next.load(Ordering::Acquire);
        // SAFETY: null, or a `Cpu` that is there for good (`start_others`).
        unsafe { next.as_ref() }
    })
}

/// The CPU with the number `index`, counted from 0, the boot CPU, as programs do.
pub fn numbered(index: usize) -> Option<&'static Cpu> {
    all().nth(index)
}

/// All CPUs but the one that this runs on.
pub fn others() -> impl Iterator<Item = &'static Cpu> {
    all().filter(|&cpu| !ptr::eq(cpu, this()))
}

/// Interrupt `cpu`, another one, so that it looks again at what it should do: which thread
/// it should run, and whether it should stop (`on_nudge`).
pub fn nudge(cpu: &Cpu) {
    arch::interrupt_cpu(cpu);
}

/// Take another CPU's `nudge`. What thread to run is chosen on every way out of the kernel,
/// so there is nothing to do for that.
#[cfg_attr(target_arch = "arm", expect(dead_code))] // TODO: the same on Arm (step 8).
pub fn on_nudge() {
    if !PANICKED.load(Ordering::Relaxed).is_null() {
        arch::halt();
    }
}

/// This CPU panicked: have the others stop as soon as they aren't in the kernel, and take no
/// more locks here. If another panicked first, this one stops too, as that one says what
/// happened. Returns false if this one did, and panicked again while it said so.
pub fn panicked() -> bool {
    let own = ptr::from_ref(this()).cast_mut();
    let (before, after) = (Ordering::AcqRel, Ordering::Acquire);
    match PANICKED.compare_exchange(ptr::null_mut(), own, before, after) {
        Ok(_) => {
            this().has_panicked.store(true, Ordering::Relaxed);
            others().for_each(nudge);
            true
        }
        Err(first) if first == own => false,
        Err(_) => arch::halt(),
    }
}

/// This CPU comes into the kernel (`Cpu::presence`), when no audit is under way.
pub fn enter() {
    let presence = &this().presence;
    presence.enter();
    #[cfg(feature = "audit")]
    while crate::audit::is_under_way() {
        presence.leave();
        while crate::audit::is_under_way() {
            core::hint::spin_loop();
        }
        presence.enter();
    }
}

/// This CPU leaves the kernel.
pub fn leave() {
    this().presence.leave();
}

/// Wait until every other CPU was outside the kernel at some moment since the call: none
/// has anything any more that nobody can find now. The caller must have no lock but that on
/// capabilities, which nobody waits for in the kernel.
pub fn wait_for_others() {
    Presence::wait(others().map(|cpu| &cpu.presence));
}

/// Do `work`, which an interrupt in the kernel is for. It mostly comes while the CPU
/// sleeps, so outside the kernel.
pub fn in_interrupt(work: impl FnOnce()) {
    let was_outside = !this().presence.is_inside();
    if was_outside {
        enter();
    }
    work();
    if was_outside {
        leave();
    }
}
