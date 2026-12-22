//! The heap: the global allocator behind `alloc` (`Box`, `Vec`, `String`).
//!
//! A first-fit free list (the `linked_list_allocator` crate) over a range of
//! the program's address space. The heap starts empty and grows upward on
//! demand: frames are retyped from untyped memory and mapped at the top, with
//! page tables added as the range needs them. The memory is the region the
//! program gave the runtime, or chunks it takes from the program's memory
//! account as it grows (`runtime::Memory`). Before the runtime is initialised,
//! or once the range or the memory runs out, allocation fails (and `alloc`
//! panics).
//!
//! The capabilities to its pages are in CNodes of its own (`PageSlots`), so a
//! heap of any size takes a few of the program's slots, not one per page.
//!
//! TODO: return memory: the heap never shrinks, and freed frames stay
//! mapped. Needed once long-running services allocate in bursts.

use core::alloc::{GlobalAlloc, Layout};
use core::ops::Range;
use core::ptr::{self, NonNull};

use linked_list_allocator::Heap;
use sap_sys::abi::object::{self, MAX_RETYPE_COUNT};
use sap_sys::abi::{attr, error, rights};
use sap_sys::sys::Error;
use sap_sys::{untyped, vspace};

use crate::account;
use crate::runtime::Memory;
use crate::slots::space::{self, CNode, HEAP_NODE, MAX_RADIX, NUMBERS_PER_NODE};
use crate::slots::{self, slot};
use crate::sync::Mutex;

const PAGE: usize = 4096;

/// The least the heap grows by if there is memory for it, to keep growth system
/// calls rare.
const GROW_MIN: usize = 64 * 1024;

/// log2 of the smallest chunk it takes from an account.
const MIN_CHUNK_BITS: u32 = 16;

struct Grower {
    heap: Heap,
    /// Mapped from `start` up to `top`; `top..end` is reserved and not mapped
    /// yet.
    start: usize,
    top: usize,
    end: usize,
    vspace: usize,
    /// Where more memory comes from.
    memory: Memory,
    /// The untyped memory that pages come from now, and how many are left in it;
    /// for a region the program gave, that is known only by trying.
    untyped: usize,
    left: Option<usize>,
    slots: PageSlots,
}

static HEAP: Mutex<Option<Grower>> = Mutex::new(None);

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

struct Allocator;

// SAFETY: allocations come from the free list, under the lock; the list
// only covers memory the heap mapped and nothing else uses.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut heap = HEAP.lock();
        let Some(heap) = heap.as_mut() else {
            return ptr::null_mut();
        };
        if let Ok(block) = heap.heap.allocate_first_fit(layout) {
            return block.as_ptr();
        }

        // Enough for the block wherever alignment puts it, plus the list's
        // bookkeeping.
        let needed = layout.size() + layout.align() + 2 * size_of::<usize>();
        // If it fails partway, what there is now may still be enough.
        let _ = heap.grow(needed);
        let block = heap.heap.allocate_first_fit(layout);
        block.map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let mut heap = HEAP.lock();
        let heap = heap.as_mut().expect("heap: freeing without a heap");
        // SAFETY: `alloc` returned `block` for `layout` (the caller's
        // guarantee), so it is non-null and from this list.
        unsafe { heap.heap.deallocate(NonNull::new_unchecked(block), layout) };
    }
}

/// Start an empty heap that may grow over `region` (page-aligned, unused),
/// mapped in `vspace`: first with the pages of `untyped`, of which `left` are
/// left if that is known, then with more from `memory`. `notification` is the
/// heap lock's.
pub(crate) fn init(
    vspace: usize,
    memory: Memory,
    untyped: usize,
    left: Option<usize>,
    region: Range<usize>,
    notification: usize,
) {
    assert!(
        region.start.is_multiple_of(PAGE) && region.end.is_multiple_of(PAGE),
        "heap: region not page-aligned"
    );
    let mut heap = HEAP.lock();
    assert!(heap.is_none(), "heap: already initialised");
    *heap = Some(Grower {
        heap: Heap::empty(),
        start: region.start,
        top: region.start,
        end: region.end,
        vspace,
        memory,
        untyped,
        left,
        slots: PageSlots::NONE,
    });
    drop(heap);
    HEAP.set_notification(notification);
}

/// How much of the address range is mapped, in bytes.
pub fn mapped() -> usize {
    HEAP.lock().as_ref().map_or(0, |h| h.top - h.start)
}

fn no_memory() -> Error {
    Error(error::NOT_ENOUGH_MEMORY)
}

/// The most page tables that mapping `pages` more can take: one per 512 pages,
/// one that they start in the middle of, and one above those.
fn tables_for(pages: usize) -> usize {
    pages / 512 + 2
}

impl Grower {
    /// Map at least `needed` more bytes at the top and give them to the list. If
    /// it fails partway, the list has what was mapped before.
    fn grow(&mut self, needed: usize) -> Result<(), Error> {
        let needed = needed.div_ceil(PAGE);
        if needed > (self.end - self.top) / PAGE {
            return Err(no_memory());
        }

        let mut pages = self.reserve(needed)?;
        while pages > 0 {
            let mapped = self.map_run(pages)?;
            pages -= mapped;
        }
        Ok(())
    }

    /// Make sure that there is memory for `needed` more pages, taking a chunk of
    /// the account if what is left isn't enough; how many pages to map, which
    /// may be more.
    fn reserve(&mut self, needed: usize) -> Result<usize, Error> {
        let room = (self.end - self.top) / PAGE;
        let wanted = needed.max(GROW_MIN / PAGE).min(room);
        let (Memory::Account(account), Some(left)) = (self.memory, self.left) else {
            return Ok(wanted);
        };

        if needed + tables_for(needed) <= left {
            let fits = left - tables_for(left);
            return Ok(wanted.min(fits).max(needed));
        }

        let size = (wanted + tables_for(wanted)) * PAGE;
        let bits = size.next_power_of_two().trailing_zeros();
        let bits = bits.max(MIN_CHUNK_BITS);
        let arrived = slots::alloc().ok_or(no_memory())?;
        if account::allocate(account, bits as u8, slot(arrived)).is_err() {
            slots::free(arrived);
            return Err(no_memory());
        }

        // It takes the last one's slot. What was made from that one stays, as
        // the memory manager has a capability to it.
        slot(self.untyped).delete()?;
        slot(self.untyped).move_from(slot(arrived))?;
        slots::free(arrived);
        self.left = Some((1 << bits) / PAGE);
        Ok(wanted)
    }

    /// Map up to `pages` pages at the top, as many as one retype makes with
    /// their capabilities next to each other, and give them to the list; how
    /// many.
    fn map_run(&mut self, pages: usize) -> Result<usize, Error> {
        let mut count = self
            .slots
            .room_for(pages.min(MAX_RETYPE_COUNT), self.memory)?;
        let first = self.slots.free.start;
        while let Err(error) =
            untyped::retype(self.untyped, object::FRAME_4K, 0, slot(first), count)
        {
            // A region the program gave may have a few pages left.
            if count == 1 {
                return Err(error);
            }
            count /= 2;
        }
        self.slots.free.start += count;
        self.count_out(count);

        let mut mapped = 0;
        let mut result = Ok(());
        while mapped < count && result.is_ok() {
            result = self.map_page(first + mapped, self.top + mapped * PAGE);
            if result.is_ok() {
                mapped += 1;
            }
        }
        // There was no memory for a page table: the frames left are of no use.
        for frame in first + mapped..first + count {
            let _ = slot(frame).delete();
        }

        self.extend(mapped * PAGE);
        result.map(|()| mapped)
    }

    /// Map the frame in slot `frame` at `address`, adding the page tables it
    /// needs.
    fn map_page(&mut self, frame: usize, address: usize) -> Result<(), Error> {
        let vspace = self.vspace;
        let mut new_table = || {
            let table = self.slots.free.start;
            assert!(!self.slots.free.is_empty(), "heap: no slot for a table");
            untyped::retype(self.untyped, object::PAGE_TABLE, 0, slot(table), 1)?;
            self.slots.free.start += 1;
            self.count_out(1);
            Ok(table)
        };
        vspace::map_frame_with_tables(
            frame,
            vspace,
            address,
            rights::READ | rights::WRITE,
            attr::EXECUTE_NEVER | attr::CAPABILITIES,
            &mut new_table,
        )
    }

    /// Give the `bytes` just mapped at the top to the list.
    fn extend(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        // SAFETY: the new pages are mapped read-write, unused, and directly
        // above what the list already has (or start it).
        unsafe {
            if self.heap.size() == 0 {
                self.heap.init(sap_sys::address::mapped(self.top), bytes);
            } else {
                self.heap.extend(bytes);
            }
        }
        self.top += bytes;
    }

    /// `pages` pages of `untyped` are used now.
    fn count_out(&mut self, pages: usize) {
        if let Some(left) = &mut self.left {
            *left -= pages;
        }
    }
}

/// Slots for the capabilities to the heap's pages, frames and page tables. They
/// are never used again once a page is mapped, but must stay somewhere, as
/// deleting the last one unmaps the page. They are in CNodes the heap makes for
/// them. Only the one that is being filled is in the program's capability
/// space, at the place kept for it, `HEAP_NODE`; of a full one the heap keeps
/// the capability alone.
struct PageSlots {
    /// The numbers of the free slots in the CNode being filled.
    free: Range<usize>,
    /// log2 of its slots; 0 before there is one.
    radix: usize,
}

/// log2 of the slots in the first one: enough for the first growth. Each is
/// twice as large as the last, up to `MAX_RADIX`.
const FIRST_RADIX: usize = 6;

impl PageSlots {
    const NONE: PageSlots = PageSlots {
        free: 0..0,
        radix: 0,
    };

    /// How many of `pages` frames there are free slots for, at least one, with
    /// slots to spare for the page tables that mapping them can take: the
    /// CNode must stay where it is until they are mapped. A new CNode, if one
    /// is needed, comes from `memory`.
    fn room_for(&mut self, pages: usize, memory: Memory) -> Result<usize, Error> {
        let tables = tables_for(pages);
        if self.free.len() <= tables {
            self.add_cnode(memory)?;
        }
        Ok(pages.min(self.free.len() - tables))
    }

    fn add_cnode(&mut self, memory: Memory) -> Result<(), Error> {
        let radix = match self.radix {
            0 => FIRST_RADIX,
            last => (last + 1).min(MAX_RADIX),
        };

        let scratch = slots::alloc().ok_or(no_memory())?;
        let Some(capability) = slots::alloc() else {
            slots::free(scratch);
            return Err(no_memory());
        };
        let made = CNode::make(memory, radix, capability, scratch);
        slots::free(scratch);
        if let Err(error) = made {
            slots::free(capability);
            return Err(error);
        }

        if self.radix != 0 {
            space::unmount(HEAP_NODE).expect("heap: its last CNode");
        }
        space::mount(HEAP_NODE, capability, radix).expect("heap: its new CNode");
        let first = HEAP_NODE * NUMBERS_PER_NODE;
        self.free = first..first + (1 << radix);
        self.radix = radix;
        Ok(())
    }
}
