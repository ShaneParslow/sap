//! Loading a program into a new process: its own address space, capability
//! space and thread, built from untyped memory the caller provides. The
//! root task starts the first three programs with it, and the third of them, the
//! loader (`user/programs/loader`), every other.
//!
//! The image is a static position-independent ELF, like the root task's
//! (`image`). Each page is filled through a scratch mapping in the caller's
//! address space, with relocations applied, then mapped into the new address
//! space with its segment's permissions (`space`). The new thread follows the
//! process ABI (`sap_process`): the stack pointer at the top of its stack, the thread
//! pointer at its IPC buffer, and as its first argument the address of its startup record
//! (`sap_process::Startup`), in read-only pages that also hold the bootstrap message. Its
//! CNode holds its runtime capabilities in the `process_slot` slots, then its imports.
//!
//! An object goes with the last capability to it, so somebody has to have those to the
//! process's pages and page tables for as long as it runs. They are in a CNode of their
//! own, made of the same memory (`parts`): whoever has the one to that has the process.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod arch;
mod image;
mod parts;
mod space;

use sap_abi::{AddressRange, SlotRange, attr, object, reg, rights};
use sap_process::{BOOTSTRAP_OFFSET, Startup, process_slot};
use sap_sys::cnode::{SlotRef, WORD};
use sap_sys::sys::Error;
use sap_sys::{tcb, untyped, vspace};

use crate::image::Image;
use crate::parts::Parts;
use crate::space::Space;

/// The page size.
/// TODO: from the startup record, as other architectures' differ.
const PAGE: usize = 4096;
/// Where images are placed (as the kernel places the root task).
const LOAD_BASE: usize = 0x1_0000;
const DEFAULT_STACK_PAGES: usize = 4;
/// log2 of a new process's slot count unless the caller asks for more;
/// slot 0 stays empty.
pub const DEFAULT_CNODE_RADIX: usize = 6;

/// What the loader takes from its caller.
#[derive(Clone, Copy)]
pub struct Parent {
    /// The caller's root CNode, address space, ASID pool and an authority
    /// thread for priorities.
    pub cnode: usize,
    pub vspace: usize,
    pub asid_pool: usize,
    pub authority: usize,
    /// Untyped memory every object of the new process is made from.
    pub untyped: usize,
    /// An unused page of the caller's addresses, with page tables in place, for
    /// filling pages through.
    pub scratch: usize,
    /// Every address a program may use is below this (`sap_process::Startup`).
    pub user_end: usize,
    /// Ticks per second of the time counter, how many CPUs there are, and what the
    /// machine offers (`sap_process::startup_flags`), passed on in startup records.
    pub timer_hz: u64,
    pub cpus: usize,
    pub flags: usize,
}

/// What the new process starts with, besides its image.
pub struct Launch<'a> {
    pub priority: usize,
    /// The highest priority the process may give its own threads.
    pub max_priority: usize,
    /// The number of the CPU it runs on, and its other threads if it doesn't say
    /// otherwise; none is the caller's.
    pub cpu: Option<usize>,
    /// log2 of the number of slots in the process's CNode.
    pub cnode_radix: usize,
    /// Size of the main thread's stack, in pages.
    pub stack_pages: usize,
    /// log2 of the size of the spare untyped memory the process gets as
    /// its own (`process_slot::UNTYPED`), made from the caller's; none if
    /// `None`.
    pub spare_bits: Option<usize>,
    /// The caller's endpoint capability to copy into the process's
    /// parent slot (normally badged, so the caller knows who calls).
    pub parent_endpoint: Option<usize>,
    /// The caller's capability to the process's memory account, to copy
    /// into its account slot.
    pub account: Option<usize>,
    /// The capabilities to give as the process's imports, in order, in any CNode that
    /// the caller has.
    pub imports: &'a [(SlotRef, Give)],
    /// The bootstrap message.
    pub bootstrap: &'a [u8],
}

/// How a capability is given to the new process.
#[derive(Clone, Copy)]
pub enum Give {
    /// A copy with these rights; the caller keeps its own.
    Copy(usize),
    /// The capability itself; the slot it was in ends empty.
    Move,
}

/// The defaults: no spare untyped, no parent, no imports, a 64-slot CNode, a
/// 16 KiB stack, no right to raise priorities, and the caller's CPU.
pub const LAUNCH: Launch<'static> = Launch {
    priority: 0,
    max_priority: 0,
    cpu: None,
    cnode_radix: DEFAULT_CNODE_RADIX,
    stack_pages: DEFAULT_STACK_PAGES,
    spare_bits: None,
    parent_endpoint: None,
    account: None,
    imports: &[],
    bootstrap: &[],
};

/// Free slots of the caller's root CNode, handed out in order.
pub struct Slots {
    pub next: usize,
    pub end: usize,
}

impl Slots {
    fn take(&mut self) -> Result<usize, LoadError> {
        if self.next >= self.end {
            return Err(LoadError::OutOfSlots);
        }
        self.next += 1;
        Ok(self.next - 1)
    }

    /// Give `slot` back, empty again, if it was the last one taken.
    fn put_back(&mut self, slot: usize) {
        if slot + 1 == self.next {
            self.next = slot;
        }
    }
}

/// Why a process couldn't be loaded. Whatever was built before the error
/// is left in the caller's slots, made from the caller's untyped memory;
/// revoking that memory removes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// The image isn't a position-independent executable this loader can
    /// load, and why.
    BadImage(&'static str),
    /// The launch asks for more than fits: too many imports, or too large a
    /// stack or bootstrap message.
    BadLaunch(&'static str),
    /// The caller's `Slots` ran out.
    OutOfSlots,
    /// A system call failed; for retype, usually for lack of untyped
    /// memory.
    Sys(Error),
}

impl From<Error> for LoadError {
    fn from(e: Error) -> Self {
        Self::Sys(e)
    }
}

/// A loaded process, configured but not started. Its fields are the caller's slots with
/// capabilities to its main objects.
pub struct Process {
    pub tcb: usize,
    pub cnode: usize,
    pub cnode_radix: usize,
    pub vspace: usize,
    /// The CNode with the capabilities to all it is made of. The process ends when that
    /// goes, and what the caller has of the others.
    pub parts: usize,
    /// Addresses in whole pages, with nothing mapped at them, for the process to use.
    pub addresses: AddressRange,
}

impl Process {
    /// Copy the caller's capability `cap` into slot `index` of the
    /// process's CNode, with `rights`.
    pub fn give(
        &self,
        parent: &Parent,
        index: usize,
        cap: usize,
        rights: usize,
    ) -> Result<(), Error> {
        self.slot(index)
            .copy_from(SlotRef::new(parent.cnode, cap), rights)
    }

    /// Slot `index` of the process's CNode, named through the caller's.
    pub fn slot(&self, index: usize) -> SlotRef {
        SlotRef {
            root: self.cnode,
            index,
            depth: self.cnode_radix,
        }
    }

    /// Add page tables to the process's address space until `va` has every
    /// level, so a frame can later be mapped there without untyped memory.
    pub fn map_tables(
        &self,
        parent: &Parent,
        slots: &mut Slots,
        va: usize,
    ) -> Result<(), LoadError> {
        self.space(parent, slots).add_tables(va)
    }

    /// Let the process run.
    pub fn start(&self) -> Result<(), Error> {
        tcb::resume(self.tcb)
    }

    /// Map the caller's frame capability `frame` at `va` in the process's
    /// address space (adding page tables as needed). The capability is then
    /// that mapping; copy it first to map the frame elsewhere too.
    pub fn map_frame(
        &self,
        parent: &Parent,
        slots: &mut Slots,
        frame: usize,
        va: usize,
        granted: usize,
    ) -> Result<(), LoadError> {
        self.space(parent, slots)
            .map(frame, va, granted, attr::EXECUTE_NEVER)
    }

    /// Its address space, to add to. What is made for that stays in `slots`.
    fn space<'a>(&self, parent: &'a Parent, slots: &'a mut Slots) -> Space<'a> {
        Space {
            parent,
            slots,
            root: self.vspace,
            parts: None,
        }
    }
}

/// Make an object from the parent's untyped memory, in the next of `slots`.
/// `size_bits` counts only for types without a fixed size.
fn retype(
    parent: &Parent,
    slots: &mut Slots,
    object_type: usize,
    size_bits: usize,
) -> Result<usize, LoadError> {
    let slot = slots.take()?;
    untyped::retype(
        parent.untyped,
        object_type,
        size_bits,
        SlotRef::new(parent.cnode, slot),
        1,
    )?;
    Ok(slot)
}

/// Where a process's image, its stack and the pages below that are.
///
/// The stack ends a page below the top of user space, leaving a guard; the IPC buffer
/// and then the startup pages sit below it, each after a guard page, as the root
/// task's do. What is between those and the image, but for a guard page at either end, is
/// for the process to use.
struct Layout {
    addresses: AddressRange,
    stack_bottom: usize,
    stack_top: usize,
    ipc_buffer: usize,
    /// The first of the pages with the startup record and bootstrap message,
    /// and how many there are.
    startup: usize,
    startup_pages: usize,
}

impl Layout {
    /// The layout that `launch` needs for an image of `image_size` bytes, in addresses
    /// below `user_end`, unless there aren't as many.
    fn new(launch: &Launch, image_size: usize, user_end: usize) -> Option<Layout> {
        let startup_pages = (BOOTSTRAP_OFFSET + launch.bootstrap.len()).div_ceil(PAGE);
        // With the guard pages above the IPC buffer and the startup pages,
        // and the buffer.
        let pages = launch.stack_pages.checked_add(startup_pages + 3)?;
        let stack_top = user_end - PAGE;
        let startup = stack_top.checked_sub(pages.checked_mul(PAGE)?)?;

        let image_end = LOAD_BASE.checked_add(image_size)?;
        let addresses = AddressRange {
            start: image_end.checked_next_multiple_of(PAGE)? + PAGE,
            end: startup.checked_sub(PAGE)?,
        };
        if addresses.start > addresses.end {
            return None;
        }

        let stack_bottom = stack_top - launch.stack_pages * PAGE;
        Some(Layout {
            addresses,
            stack_bottom,
            stack_top,
            ipc_buffer: stack_bottom - 2 * PAGE,
            startup,
            startup_pages,
        })
    }
}

/// Load `image` into a new process. It takes a few of `slots`, however large the image is.
pub fn load(
    image: &[u8],
    parent: &Parent,
    slots: &mut Slots,
    launch: &Launch,
) -> Result<Process, LoadError> {
    let first_free = process_slot::FIRST_IMPORT + launch.imports.len();
    if first_free > 1 << launch.cnode_radix {
        return Err(LoadError::BadLaunch("too many imports"));
    }
    let image = Image::parse(image)?;
    let layout = Layout::new(launch, image.size()?, parent.user_end);
    let layout = layout.ok_or(LoadError::BadLaunch(
        "too large an image, a stack or a bootstrap message",
    ))?;

    let root = retype(parent, slots, object::PAGE_TABLE, 0)?;
    vspace::assign_asid(parent.asid_pool, root)?;
    let cnode = retype(parent, slots, object::CNODE, launch.cnode_radix)?;
    let thread = retype(parent, slots, object::TCB, 0)?;

    let pages = image.pages()? + launch.stack_pages + layout.startup_pages;
    let mut space = Space {
        parent,
        root,
        parts: Some(Parts::new(parent, slots, pages)?),
        slots,
    };
    map_image(&mut space, &image)?;
    let buffer = map_stack(&mut space, &layout, launch.stack_pages)?;

    let record = Startup {
        timer_hz: parent.timer_hz,
        cpus: parent.cpus,
        flags: parent.flags,
        priority: launch.priority,
        ipc_buffer: layout.ipc_buffer,
        stack: AddressRange {
            start: layout.stack_bottom,
            end: layout.stack_top,
        },
        addresses: layout.addresses,
        user_end: parent.user_end,
        cnode_radix: launch.cnode_radix,
        imports: SlotRange {
            start: process_slot::FIRST_IMPORT,
            end: first_free,
        },
        free: SlotRange {
            start: first_free,
            end: 1 << launch.cnode_radix,
        },
        bootstrap_len: launch.bootstrap.len(),
    };
    map_startup(&mut space, &layout, record, launch.bootstrap)?;
    let Space { slots, parts, .. } = space;
    let mut parts = parts.expect("loader: made above");

    // The thread's capability space is the new CNode, with a guard so that
    // full-width addresses name its slots directly.
    let guarded = slots.take()?;
    let guard = WORD - launch.cnode_radix; // guard size in bits, guard value 0
    SlotRef::new(parent.cnode, guarded).mint_from(
        SlotRef::new(parent.cnode, cnode),
        rights::ALL,
        guard as u64,
    )?;

    tcb::configure(thread, guarded, root, Some((buffer, layout.ipc_buffer)))?;
    tcb::set_priority(thread, parent.authority, launch.priority)?;
    tcb::set_mc_priority(thread, parent.authority, launch.max_priority)?;
    if let Some(cpu) = launch.cpu {
        tcb::set_cpu(thread, cpu)?;
    }
    let mut regs = [0; reg::COUNT];
    regs[reg::PC] = LOAD_BASE.wrapping_add(image.entry());
    regs[reg::SP] = layout.stack_top;
    regs[reg::TP] = layout.ipc_buffer;
    regs[reg::A0] = layout.startup;
    tcb::write_registers(thread, false, &regs)?;

    let process = Process {
        tcb: thread,
        cnode,
        cnode_radix: launch.cnode_radix,
        vspace: root,
        parts: parts.cnode,
        addresses: layout.addresses,
    };
    let from = |cap| SlotRef::new(parent.cnode, cap);
    process.give(parent, process_slot::CNODE, guarded, rights::ALL)?;
    process
        .slot(process_slot::IPC_BUFFER)
        .move_from(from(buffer))?;
    give_capabilities(&process, parent, slots, launch)?;

    for own in [thread, cnode, root] {
        parts.next().copy_from(from(own), rights::ALL)?;
    }
    parts.keep(from(guarded))?;
    Ok(process)
}

/// Fill and map every page of `image`.
fn map_image(space: &mut Space, image: &Image) -> Result<(), LoadError> {
    for segment in image.segments() {
        let segment = segment?;
        for page in segment.pages() {
            let frame = space.filled_frame(|bytes| image.fill(&segment, page, bytes))?;
            space.map(frame, LOAD_BASE + page, segment.granted, segment.attributes)?;
            space.keep(frame)?;
        }
    }
    Ok(())
}

/// Map a stack of `pages` pages, and the IPC buffer; the buffer's frame.
fn map_stack(space: &mut Space, layout: &Layout, pages: usize) -> Result<usize, LoadError> {
    let read_write = rights::READ | rights::WRITE;
    // Private to the process: it may keep capabilities there.
    let stack = attr::EXECUTE_NEVER | attr::CAPABILITIES;
    for page in 0..pages {
        let frame = space.frame()?;
        space.map(frame, layout.stack_bottom + page * PAGE, read_write, stack)?;
        space.keep(frame)?;
    }

    let buffer = space.frame()?;
    space.map(buffer, layout.ipc_buffer, read_write, attr::EXECUTE_NEVER)?;
    Ok(buffer)
}

/// Map the startup pages, read-only: `record`, then `bootstrap`.
fn map_startup(
    space: &mut Space,
    layout: &Layout,
    record: Startup,
    bootstrap: &[u8],
) -> Result<(), LoadError> {
    let mut record = Some(record);
    for page in 0..layout.startup_pages {
        let frame = space.filled_frame(|bytes| {
            if let Some(record) = record.take() {
                // SAFETY: the page is aligned for the record and large
                // enough.
                unsafe { bytes.as_mut_ptr().cast::<Startup>().write(record) };
            }

            // The part of the message that lands in this page.
            let start = page * PAGE;
            let from = start.max(BOOTSTRAP_OFFSET);
            let to = (start + PAGE).min(BOOTSTRAP_OFFSET + bootstrap.len());
            if from < to {
                let part = &bootstrap[from - BOOTSTRAP_OFFSET..to - BOOTSTRAP_OFFSET];
                bytes[from - start..to - start].copy_from_slice(part);
            }
        })?;
        let va = layout.startup + page * PAGE;
        space.map(frame, va, rights::READ, attr::EXECUTE_NEVER)?;
        space.keep(frame)?;
    }
    Ok(())
}

/// Give `process` what `launch` says, and its own objects.
fn give_capabilities(
    process: &Process,
    parent: &Parent,
    slots: &mut Slots,
    launch: &Launch,
) -> Result<(), LoadError> {
    process.give(parent, process_slot::TCB, process.tcb, rights::ALL)?;
    process.give(parent, process_slot::VSPACE, process.vspace, rights::ALL)?;
    if let Some(bits) = launch.spare_bits {
        let spare = retype(parent, slots, object::UNTYPED, bits)?;
        let spare = SlotRef::new(parent.cnode, spare);
        process.slot(process_slot::UNTYPED).move_from(spare)?;
    }
    if let Some(endpoint) = launch.parent_endpoint {
        process.give(parent, process_slot::PARENT, endpoint, rights::ALL)?;
    }
    if let Some(account) = launch.account {
        process.give(parent, process_slot::ACCOUNT, account, rights::ALL)?;
    }

    for (index, &(from, give)) in launch.imports.iter().enumerate() {
        let import = process.slot(process_slot::FIRST_IMPORT + index);
        match give {
            Give::Copy(rights) => import.copy_from(from, rights)?,
            Give::Move => import.move_from(from)?,
        }
    }
    Ok(())
}
