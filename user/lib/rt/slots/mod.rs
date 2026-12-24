//! The program's capability slots: which are free, and more when they run out.
//!
//! A slot is named by a number, which is also its capability address: `slot`
//! turns it into what the system calls take. The numbers a program starts with
//! are those of the CNode its parent made. When few are left, the runtime adds
//! another CNode, paid for by the program's memory (`runtime::Memory`), with
//! numbers of its own (`space`), and gives it back once all its slots are free.
//!
//! A slot's number never changes while it is in use: programs keep it like a
//! pointer. So one slot in use keeps its whole CNode. Free slots are handed out
//! from the lowest number up, which lets the CNodes added last empty first.
//!
//! The heap's pages don't take slots from here (`crate::heap`). Nothing in this
//! module allocates from the heap, which needs it to grow.

use core::ops::Range;

use sap_process::process_slot;
use sap_sys::cnode::SlotRef;

use crate::runtime::Memory;
use crate::sync::Mutex;

mod owned;
pub(crate) mod space;

pub use owned::OwnedSlot;
use space::{CNode, MAX_RADIX, NODES, NUMBERS_PER_NODE};

/// Slots kept free, so that there are some to add a CNode with: one for the
/// memory it is made from, one for the capability to it.
const RESERVE: usize = 2;

/// log2 of the slots of the smallest CNode added. Its size, 16 KiB, is a chunk
/// an account hands out.
const MIN_RADIX: usize = 8;

const BITS: usize = u64::BITS as usize;

/// The size of the bitmap of slots in use, in words.
///
/// TODO: take the bitmap from the program's memory as well, once a program
/// needs more than these 32768 slots.
const WORDS: usize = 512;

/// The slots the runtime hands out from one CNode of the program's space.
#[derive(Clone, Copy)]
struct Node {
    /// The numbers of its slots.
    start: usize,
    len: usize,
    /// How many of them are free.
    free: usize,
    /// Where its part of the bitmap starts, in words: bit `i` is slot
    /// `start + i`, set if in use.
    word: usize,
    /// The CNode, if the runtime added it; none for the program's first.
    added: Option<CNode>,
}

struct Slots {
    /// By their place in the space; the program's first CNode is at 0.
    nodes: [Option<Node>; NODES],
    used: [u64; WORDS],
    /// What more CNodes are made from; none before `init`.
    memory: Option<Memory>,
}

static SLOTS: Mutex<Slots> = Mutex::new(Slots {
    nodes: [None; NODES],
    used: [0; WORDS],
    memory: None,
});

/// Slot `number` of this program's capability space.
pub const fn slot(number: usize) -> SlotRef {
    SlotRef::new(process_slot::CNODE, number)
}

/// Manage `range`: slots of the program's first CNode it doesn't otherwise use,
/// all empty. More come from `memory`. `notification` is for the lock.
pub(crate) fn init(range: Range<usize>, memory: Memory, notification: usize) {
    let mut slots = SLOTS.lock();
    assert!(slots.memory.is_none(), "slots: already initialised");
    assert!(range.end <= NUMBERS_PER_NODE, "slots: too large a CNode");

    slots.memory = Some(memory);
    slots.nodes[0] = Some(Node {
        start: range.start,
        len: range.len(),
        free: range.len(),
        word: 0,
        added: None,
    });
    drop(slots);
    SLOTS.set_notification(notification);
}

/// One free slot, or none if every slot is in use and there is no memory for
/// more.
pub fn alloc() -> Option<usize> {
    alloc_range(1)
}

/// `count` consecutive free slots of one CNode, by the number of the first.
pub fn alloc_range(count: usize) -> Option<usize> {
    let mut slots = SLOTS.lock();
    // While there still are slots to do it with: these may be the last. If it
    // fails, it is tried again as long as there are.
    let is_added = slots.free() < count + RESERVE && slots.add_cnode(count);

    let first = slots.take(count);
    if first.is_some() || is_added {
        return first;
    }
    // There may be as many, but not in a row.
    slots.add_cnode(count);
    slots.take(count)
}

/// Return `count` slots from `first` on. They should be empty (the caller
/// deleted or moved their capabilities), or the next user finds them full.
pub fn free_range(first: usize, count: usize) {
    let mut slots = SLOTS.lock();
    for number in first..first + count {
        slots.give_back(number);
    }
    slots.remove_empty();
}

/// Return the slot `number`, which should be empty.
pub fn free(number: usize) {
    free_range(number, 1);
}

/// How many slots there are in all, free or not.
pub fn count() -> usize {
    let slots = SLOTS.lock();
    slots.nodes.iter().flatten().map(|node| node.len).sum()
}

/// How many of them are in use.
pub fn in_use() -> usize {
    let slots = SLOTS.lock();
    slots
        .nodes
        .iter()
        .flatten()
        .map(|node| node.len - node.free)
        .sum()
}

impl Node {
    fn is_used(&self, used: &[u64; WORDS], index: usize) -> bool {
        used[self.word + index / BITS] >> (index % BITS) & 1 != 0
    }

    /// The first of `count` consecutive free slots, by index.
    fn find(&self, used: &[u64; WORDS], count: usize) -> Option<usize> {
        if self.free < count {
            return None;
        }

        let mut run = 0;
        let mut index = 0;
        while index < self.len {
            // Skip what is full a word at a time.
            if index.is_multiple_of(BITS) && used[self.word + index / BITS] == u64::MAX {
                run = 0;
                index += BITS;
                continue;
            }

            run = if self.is_used(used, index) {
                0
            } else {
                run + 1
            };
            index += 1;
            if run == count {
                return Some(index - count);
            }
        }
        None
    }

    /// The words of the bitmap it uses.
    fn words(&self) -> Range<usize> {
        self.word..self.word + self.len.div_ceil(BITS)
    }
}

impl Slots {
    fn free(&self) -> usize {
        self.nodes.iter().flatten().map(|node| node.free).sum()
    }

    /// Mark `count` consecutive free slots as in use, the lowest there are; the
    /// number of the first.
    fn take(&mut self, count: usize) -> Option<usize> {
        if count == 0 {
            return None;
        }
        let used = &mut self.used;
        self.nodes.iter_mut().flatten().find_map(|node| {
            let first = node.find(used, count)?;
            for index in first..first + count {
                used[node.word + index / BITS] |= 1 << (index % BITS);
            }
            node.free -= count;
            Some(node.start + first)
        })
    }

    fn give_back(&mut self, number: usize) {
        let mut nodes = self.nodes.iter_mut().flatten();
        let node = nodes.find(|node| (node.start..node.start + node.len).contains(&number));
        let node = node.expect("slots: not managed here");
        let index = number - node.start;
        assert!(
            node.is_used(&self.used, index),
            "slots: freeing a free slot"
        );
        self.used[node.word + index / BITS] &= !(1 << (index % BITS));
        node.free += 1;
    }

    /// Add a CNode with room for `count` consecutive slots; whether it worked.
    /// Its size goes with how many slots the program has already, so that a
    /// program that needs many adds few CNodes; a smaller one will do if the
    /// memory runs short.
    fn add_cnode(&mut self, count: usize) -> bool {
        let log2 = |slots: usize| slots.next_power_of_two().trailing_zeros() as usize;
        let have: usize = self.nodes.iter().flatten().map(|node| node.len).sum();
        let least = log2(count).max(MIN_RADIX);
        let wanted = log2(have / 4).clamp(least, MAX_RADIX.max(least));
        if least > MAX_RADIX {
            return false;
        }
        (least..=wanted)
            .rev()
            .any(|radix| self.add_cnode_of(radix).is_some())
    }

    /// Add a CNode of 2^`radix` slots.
    fn add_cnode_of(&mut self, radix: usize) -> Option<()> {
        let memory = self.memory?;
        let place = self.nodes.iter().position(Option::is_none)?;
        let len = 1 << radix;
        let word = self.free_words(len / BITS)?;

        let scratch = self.take(1)?;
        let Some(capability) = self.take(1) else {
            self.give_back(scratch);
            return None;
        };
        let made = CNode::make(memory, radix, capability, scratch);
        self.give_back(scratch);
        let mounted = made.and_then(|cnode| match space::mount(place, capability, radix) {
            Ok(()) => Ok(cnode),
            Err(error) => {
                cnode.destroy(memory);
                Err(error)
            }
        });
        let Ok(cnode) = mounted else {
            self.give_back(capability);
            return None;
        };

        self.nodes[place] = Some(Node {
            start: place * NUMBERS_PER_NODE,
            len,
            free: len,
            word,
            added: Some(cnode),
        });
        Some(())
    }

    /// `count` consecutive words of the bitmap no CNode uses, all zero, as all
    /// slots of a CNode that was removed were free.
    fn free_words(&self, count: usize) -> Option<usize> {
        let is_free = |first: usize| {
            let mut nodes = self.nodes.iter().flatten().map(Node::words);
            first + count <= WORDS && nodes.all(|w| w.end <= first || first + count <= w.start)
        };
        // Right after another's is enough to look at.
        let ends = self.nodes.iter().flatten().map(|node| node.words().end);
        ends.filter(|&end| is_free(end)).min()
    }

    /// Give back every added CNode whose slots are all free, as long as enough
    /// others are free that it isn't needed again at once.
    fn remove_empty(&mut self) {
        let Some(memory) = self.memory else {
            return;
        };
        loop {
            let free = self.free();
            let removable = self.nodes.iter().position(|node| {
                node.is_some_and(|node| {
                    let is_empty = node.free == node.len;
                    let is_spare = free - node.free >= RESERVE + node.len / 2;
                    let can_go = node.added.is_some_and(|cnode| cnode.is_returnable());
                    is_empty && is_spare && can_go
                })
            });
            let Some(place) = removable else {
                return;
            };

            // Its capability may be in another CNode, which can then be the
            // next to go.
            let cnode = self.nodes[place].take().and_then(|node| node.added);
            let cnode = cnode.expect("slots: the CNode just found");
            cnode.destroy(memory);
            self.give_back(cnode.capability);
        }
    }
}
