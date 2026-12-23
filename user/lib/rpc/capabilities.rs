//! Capability fields. In a message, a field that is a capability holds an
//! index into the message's table of capabilities (`Payload.capTable` in
//! `interfaces/system/rpc.capnp`), and the table says where each is: here,
//! at which place beside the message the kernel moves it.
//!
//! capnp-rust has accessors for these fields only with its own RPC code,
//! which sap doesn't use, so the accessors are generated
//! (`sap_interfaces`' build script) and call `Capabilities::get` and
//! `Gives::set`. Those reach a field through its struct's pointer section,
//! whose words Cap'n Proto's encoding fixes.

use capnp::struct_list;
use capnp::traits::IntoInternalStructReader;
use sap_channel::{Give, MAX_CAPABILITIES, Received};
use sap_sys::cnode::SlotRef;

use crate::opaque;
use crate::rpc_capnp::{cap_descriptor, payload};

/// The size of a word of a message, in bytes.
const WORD: usize = size_of::<u64>();

/// The low half of a pointer that is a capability; the high half is its index
/// in the message's table.
const CAPABILITY: u64 = 3;

/// The words of `of`'s pointer section, one per pointer field, as bytes.
fn pointers<'a>(of: impl IntoInternalStructReader<'a>) -> &'a [u8] {
    capnp::raw::get_list_bytes(capnp::raw::get_struct_pointer_section(of))
}

/// Slots that capabilities arrive in with the kernel's messages: `count` empty
/// ones from `first`, of the process's root CNode `space`.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub space: usize,
    pub first: usize,
    pub count: usize,
}

impl Window {
    /// No slots: whatever is sent stays with its sender.
    pub const NONE: Window = Window {
        space: 0,
        first: 0,
        count: 0,
    };
}

/// The capabilities one message brought, in slots of the root CNode `space`;
/// deleted when dropped.
pub(crate) struct Arrived {
    space: usize,
    received: Received,
}

impl Arrived {
    /// The `count` capabilities the kernel says it delivered into `window`.
    pub fn new(window: Window, count: usize) -> Self {
        let count = count.min(window.count).min(MAX_CAPABILITIES);
        Arrived {
            space: window.space,
            received: Received::all(window.first, count),
        }
    }

    /// None.
    pub fn none() -> Self {
        Arrived {
            space: 0,
            received: Received::default(),
        }
    }

    /// Those in slots of the root CNode `space` already.
    pub fn kept(received: Received, space: usize) -> Self {
        Arrived { space, received }
    }

    /// Those a channel `received`, moved into `window` before the channel's
    /// next message replaces them. Those that don't fit are left behind.
    pub fn moved(received: Received, window: Window) -> Self {
        Arrived {
            space: window.space,
            received: received.moved(window.space, window.first, window.count),
        }
    }

    pub fn received(&self) -> Received {
        self.received
    }
}

impl Drop for Arrived {
    fn drop(&mut self) {
        for slot in (0..self.received.len()).filter_map(|i| self.received.get(i)) {
            let _ = SlotRef::new(self.space, slot).delete();
        }
    }
}

/// The capabilities that came with a message.
#[derive(Clone, Copy)]
pub struct Capabilities<'a> {
    table: Option<struct_list::Reader<'a, cap_descriptor::Owned>>,
    received: Received,
}

impl<'a> Capabilities<'a> {
    /// Those of `payload`, whose kernel capabilities are `received`.
    pub(crate) fn new(payload: Option<payload::Reader<'a>>, received: Received) -> Self {
        Capabilities {
            table: payload.and_then(|payload| payload.get_cap_table().ok()),
            received,
        }
    }

    /// The slot of the capability in pointer field `field` of `of`. None if
    /// the field is empty or the capability didn't arrive.
    ///
    /// It stays in that slot only until the next message: whoever keeps it
    /// moves it out. What kind of capability it is, only the kernel can say
    /// (`CNODE_IDENTIFY`), or the server whose object it is
    /// (`CNODE_READ_BADGE`): the sender chose it.
    pub fn get<'s>(&self, of: impl IntoInternalStructReader<'s>, field: usize) -> Option<usize> {
        // A sender with an older version of the struct has no such field.
        let (words, _) = pointers(of).as_chunks::<WORD>();
        let word = u64::from_le_bytes(*words.get(field)?);
        if word & 0xffff_ffff != CAPABILITY {
            return None;
        }

        self.at((word >> 32) as u32)
    }

    /// The slot of the capability that is entry `index` of the message's table.
    pub(crate) fn at(&self, index: u32) -> Option<usize> {
        let descriptor = self.table?.try_get(index)?;
        self.received.get(usize::from(descriptor.get_attached_fd()))
    }
}

/// Which word of the message that starts at address `start` pointer field
/// `field` of `of` is, a struct in it. None if the struct is of an older version
/// without that field.
pub(crate) fn word_of<'a>(
    start: usize,
    of: impl IntoInternalStructReader<'a>,
    field: usize,
) -> Option<usize> {
    let pointers = pointers(of);
    let is_there = (field + 1) * WORD <= pointers.len();
    is_there.then(|| (pointers.as_ptr().addr() - start) / WORD + field)
}

/// The capabilities to send with a message, noted as its fields are written.
pub struct Gives {
    /// Where the message being written starts.
    start: usize,
    gives: [Give; MAX_CAPABILITIES],
    /// The word of the message whose field each is.
    fields: [usize; MAX_CAPABILITIES],
    count: usize,
    /// The value of unknown type in the message, if it has one: the word of its
    /// field, and the first of its own.
    opaque: Option<(usize, usize)>,
}

impl Gives {
    pub(crate) fn new(start: usize) -> Self {
        Gives {
            start,
            gives: [Give::copy(0); MAX_CAPABILITIES],
            fields: [0; MAX_CAPABILITIES],
            count: 0,
            opaque: None,
        }
    }

    /// Put `give` into pointer field `field` of `of`, a struct of the message
    /// being written. Panics beyond `MAX_CAPABILITIES` in one message.
    pub fn set<'a>(&mut self, of: impl IntoInternalStructReader<'a>, field: usize, give: Give) {
        let word = word_of(self.start, of, field).expect("rpc: no such field");
        self.set_word(word, give);
    }

    /// Put `give` at word `word` of the message.
    fn set_word(&mut self, word: usize, give: Give) {
        // A field set again.
        if let Some(i) = self.fields[..self.count].iter().position(|&f| f == word) {
            self.gives[i] = give;
            return;
        }
        assert!(self.count < MAX_CAPABILITIES, "rpc: too many capabilities");
        self.fields[self.count] = word;
        self.gives[self.count] = give;
        self.count += 1;
    }

    /// Make pointer field `field` of `of`, a struct of the message being written,
    /// the value whose words, as `Request::opaque` gave them, are at address
    /// `value` in the message, with `capabilities`: each with the word of the
    /// value it goes in. One that is left out reads as a field not set. At most
    /// one value in a message, set once.
    pub fn set_opaque<'a>(
        &mut self,
        of: impl IntoInternalStructReader<'a>,
        field: usize,
        value: usize,
        capabilities: impl IntoIterator<Item = (usize, Give)>,
    ) {
        assert!(self.opaque.is_none(), "rpc: a second value of unknown type");
        let field = word_of(self.start, of, field).expect("rpc: no such field");
        let start = (value - self.start) / WORD;
        self.opaque = Some((field, start));
        for (word, give) in capabilities {
            self.set_word(start + word, give);
        }
    }

    /// What to send beside the message, in order.
    pub fn as_slice(&self) -> &[Give] {
        &self.gives[..self.count]
    }

    /// Write the message's table into `payload`.
    pub(crate) fn describe(&self, payload: &mut payload::Builder) {
        if self.count == 0 {
            return;
        }
        let mut table = payload.reborrow().init_cap_table(self.count as u32);
        for i in 0..self.count {
            let mut descriptor = table.reborrow().get(i as u32);
            descriptor.set_none(());
            descriptor.set_attached_fd(i as u8);
        }
    }

    /// Write the fields into the finished message `words`: the builder has no
    /// way to.
    pub(crate) fn write_fields(&self, words: &mut [u64]) {
        for (i, &field) in self.fields[..self.count].iter().enumerate() {
            words[field] = (CAPABILITY | (i as u64) << 32).to_le();
        }
        if let Some((field, start)) = self.opaque {
            words[field] = opaque::moved_root(words[start], start, field);
        }
    }
}
