//! Capability fields. In a message, a field that is a capability holds an
//! index into the message's table of capabilities (`Payload.capTable` in
//! `interfaces/system/rpc.capnp`), and the table says where each is: here,
//! at which place beside the message the kernel moves it, or which number of the
//! connection it is (`objects`).
//!
//! capnp-rust has accessors for these fields only with its own RPC code,
//! which sap doesn't use, so the accessors are generated
//! (`sap_interfaces`' build script) and call `Capabilities::get` and
//! `Gives::set`. Those reach a field through its struct's pointer section,
//! whose words Cap'n Proto's encoding fixes.

use capnp::struct_list;
use capnp::traits::IntoInternalStructReader;
use sap_channel::{Give, MAX_CAPABILITIES, Received};
use sap_message::Exception;
use sap_message::rpc_capnp::{cap_descriptor, payload};
use sap_message::value::{self, moved_root, pointers};
use sap_sys::cnode::SlotRef;

use crate::connection::Import;
use crate::few::Few;
use crate::objects::{Hosting, Objects};

/// The size of a word of a message, in bytes.
const WORD: usize = size_of::<u64>();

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

/// What a server's own objects are recognised by in a call: the endpoint it
/// receives on, in the root CNode `space`, and the numbers of the caller's
/// connection, if it has one.
#[derive(Clone, Copy)]
pub(crate) struct Host<'a> {
    pub endpoint: usize,
    pub space: usize,
    pub objects: Option<&'a Objects<'a>>,
}

/// The capabilities that came with a message.
#[derive(Clone, Copy)]
pub struct Capabilities<'a> {
    table: Option<struct_list::Reader<'a, cap_descriptor::Owned>>,
    received: Received,
    /// Of a call: its server's.
    host: Option<Host<'a>>,
}

/// What a capability field of a message has.
#[derive(Clone, Copy)]
pub struct Field<'a> {
    descriptor: cap_descriptor::Reader<'a>,
    received: Received,
    host: Option<Host<'a>>,
}

impl Field<'_> {
    /// The slot its capability arrived in; none if it is a number, or didn't
    /// arrive.
    pub fn slot(&self) -> Option<usize> {
        let place = usize::from(self.descriptor.get_attached_fd());
        self.received.get(place)
    }

    /// In results, the object it is, if it came as a number of the connection's
    /// (`Capabilities::import`).
    pub fn import(&self) -> Option<Import> {
        match self.descriptor.which() {
            Ok(cap_descriptor::SenderHosted(number)) => Some(Import(number)),
            _ => None,
        }
    }

    /// The badge of the object it is to, one of the server's that got the call,
    /// whether a capability arrived or a number of the connection's. None if it
    /// is anything else, or was revoked.
    pub fn own(&self) -> Option<usize> {
        let host = self.host?;
        match self.descriptor.which() {
            Ok(cap_descriptor::ReceiverHosted(number)) => {
                host.objects?.badge(number, host.endpoint)
            }
            _ => {
                let arrived = SlotRef::new(host.space, self.slot()?);
                arrived.badge_on(host.endpoint).ok().flatten()
            }
        }
    }
}

impl<'a> Capabilities<'a> {
    /// Those of `payload`, whose kernel capabilities are `received`; of a call,
    /// with its server's `host`.
    pub(crate) fn new(
        payload: Option<payload::Reader<'a>>,
        received: Received,
        host: Option<Host<'a>>,
    ) -> Self {
        Capabilities {
            table: payload.and_then(|payload| payload.get_cap_table().ok()),
            received,
            host,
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
        self.field(of, field)?.slot()
    }

    /// For a server: the badge of the object of its own that pointer field
    /// `field` of `of` is to (`Field::own`).
    pub fn own<'s>(&self, of: impl IntoInternalStructReader<'s>, field: usize) -> Option<usize> {
        self.field(of, field)?.own()
    }

    /// For a caller: the object that pointer field `field` of `of`, in results,
    /// is, if it came as a number of the connection's. It is in use until it is
    /// given to `Connection::release`.
    pub fn import<'s>(
        &self,
        of: impl IntoInternalStructReader<'s>,
        field: usize,
    ) -> Option<Import> {
        self.field(of, field)?.import()
    }

    /// The number the caller passed in pointer field `field` of `of`, whatever
    /// it is.
    pub(crate) fn number<'s>(
        &self,
        of: impl IntoInternalStructReader<'s>,
        field: usize,
    ) -> Option<u32> {
        match self.field(of, field)?.descriptor.which() {
            Ok(cap_descriptor::ReceiverHosted(number)) => Some(number),
            _ => None,
        }
    }

    /// What pointer field `field` of `of` has. None if it is empty.
    fn field<'s>(&self, of: impl IntoInternalStructReader<'s>, field: usize) -> Option<Field<'a>> {
        // A sender with an older version of the struct has no such field.
        let (words, _) = pointers(of).as_chunks::<WORD>();
        let word = u64::from_le_bytes(*words.get(field)?);
        if word & 0xffff_ffff != value::CAPABILITY {
            return None;
        }

        self.at((word >> 32) as u32)
    }

    /// Entry `index` of the message's table.
    pub(crate) fn at(&self, index: u32) -> Option<Field<'a>> {
        Some(Field {
            descriptor: self.table?.try_get(index)?,
            received: self.received,
            host: self.host,
        })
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

/// What goes into a capability field of a message.
#[derive(Clone, Copy, Debug)]
pub struct Sent(What);

#[derive(Clone, Copy, Debug)]
enum What {
    /// A capability, moved or copied by the kernel.
    Capability(Give),
    /// The object that the sender's connection calls by this number.
    Import(u32),
    /// The server's own object with this badge: a number of the caller's
    /// connection, or a capability.
    Object(usize),
    /// The same, always as a capability.
    Minted(usize),
    /// A number the caller's connection has already.
    Numbered(u32),
    /// The server's object with the badge, by the number it got for this answer.
    Given { number: u32, badge: usize },
}

impl Sent {
    /// In an answer: the server's own object whose capabilities have `badge`.
    pub fn object(badge: usize) -> Self {
        Sent(What::Object(badge))
    }

    pub(crate) fn minted(badge: usize) -> Self {
        Sent(What::Minted(badge))
    }

    pub(crate) fn numbered(number: u32) -> Self {
        Sent(What::Numbered(number))
    }
}

impl From<Give> for Sent {
    fn from(give: Give) -> Self {
        Sent(What::Capability(give))
    }
}

impl From<&Import> for Sent {
    fn from(import: &Import) -> Self {
        Sent(What::Import(import.0))
    }
}

/// The capabilities to send with a message, noted as its fields are written.
///
/// Whoever sends messages has one for all of them, as with the messages' memory,
/// and only lends it: it is large, and copies of it cost more than the rest of a
/// short call.
pub struct Gives {
    /// Where the message being written starts.
    start: usize,
    /// What each capability field is to have, by the word of the message it is.
    fields: Few<(usize, Sent), MAX_CAPABILITIES>,
    /// Those the kernel moves beside the message, once it is written.
    gives: Few<Give, MAX_CAPABILITIES>,
    /// For an answer: where the server's own objects come from.
    hosting: Option<Hosting>,
    /// The word of the message that points to the params or results.
    content: usize,
    /// The value of unknown type in the message, if it has one: the word of its
    /// field, and the first of its own.
    opaque: Option<(usize, usize)>,
}

impl Gives {
    pub(crate) const fn new() -> Self {
        Gives {
            start: 0,
            fields: Few::new(),
            gives: Few::new(),
            hosting: None,
            content: 0,
            opaque: None,
        }
    }

    /// Begin a message in the memory at address `start`: nothing to send yet. An
    /// answer has its server's `hosting`.
    pub(crate) fn begin(&mut self, start: usize, hosting: Option<Hosting>) {
        self.start = start;
        self.fields.clear();
        self.gives.clear();
        self.hosting = hosting;
        self.opaque = None;
    }

    /// Put `sent` into pointer field `field` of `of`, a struct of the message
    /// being written. Panics beyond `MAX_CAPABILITIES` in one message.
    pub fn set<'a>(
        &mut self,
        of: impl IntoInternalStructReader<'a>,
        field: usize,
        sent: impl Into<Sent>,
    ) {
        let word = word_of(self.start, of, field).expect("rpc: no such field");
        self.set_word(word, sent.into());
    }

    /// Put `sent` at word `word` of the message.
    fn set_word(&mut self, word: usize, sent: Sent) {
        // A field set again.
        let mut fields = self.fields.as_mut_slice().iter_mut();
        if let Some(field) = fields.find(|field| field.0 == word) {
            field.1 = sent;
            return;
        }

        let count = self.fields.as_slice().len();
        assert!(count < MAX_CAPABILITIES, "rpc: too many capabilities");
        self.fields.push((word, sent));
    }

    /// The params or results are what pointer field `field` of `of` leads to.
    pub(crate) fn begin_content<'a>(
        &mut self,
        of: impl IntoInternalStructReader<'a>,
        field: usize,
    ) {
        self.content = word_of(self.start, of, field).expect("rpc: no such field");
    }

    /// Make pointer field `field` of `of`, a struct of the message being written,
    /// the value whose words, as `Request::opaque` gave them, are at address
    /// `value` in the message, with `capabilities`: each with the word of the
    /// value it goes in. One that is left out reads as a field not set. At most
    /// one value in a message, set once.
    pub fn set_opaque<'a, S: Into<Sent>>(
        &mut self,
        of: impl IntoInternalStructReader<'a>,
        field: usize,
        value: usize,
        capabilities: impl IntoIterator<Item = (usize, S)>,
    ) {
        let field = word_of(self.start, of, field).expect("rpc: no such field");
        self.set_opaque_word(field, value, capabilities);
    }

    /// Make the whole params or results such a value.
    pub fn set_opaque_content<S: Into<Sent>>(
        &mut self,
        value: usize,
        capabilities: impl IntoIterator<Item = (usize, S)>,
    ) {
        self.set_opaque_word(self.content, value, capabilities);
    }

    /// Make word `field` of the message lead to the value at address `value`.
    fn set_opaque_word<S: Into<Sent>>(
        &mut self,
        field: usize,
        value: usize,
        capabilities: impl IntoIterator<Item = (usize, S)>,
    ) {
        assert!(self.opaque.is_none(), "rpc: a second value of unknown type");
        let start = (value - self.start) / WORD;
        self.opaque = Some((field, start));
        for (word, sent) in capabilities {
            self.set_word(start + word, sent.into());
        }
    }

    /// What to send beside the message, in order.
    pub fn as_slice(&self) -> &[Give] {
        self.gives.as_slice()
    }

    /// The numbers the message gives, each with its object's badge.
    pub(crate) fn numbered(&self) -> impl Iterator<Item = (u32, usize)> {
        let fields = self.fields.as_slice().iter();
        fields.filter_map(|(_, sent)| match sent.0 {
            What::Given { number, badge } => Some((number, badge)),
            _ => None,
        })
    }

    /// Write the message's table into `payload`. Fails if a capability to one of
    /// the server's objects can't be made.
    pub(crate) fn describe(&mut self, payload: &mut payload::Builder) -> Result<(), Exception> {
        let Gives {
            fields,
            gives,
            hosting,
            ..
        } = self;
        let fields = fields.as_mut_slice();
        if fields.is_empty() {
            return Ok(());
        }

        let mut table = payload.reborrow().init_cap_table(fields.len() as u32);
        for (i, (_, sent)) in fields.iter_mut().enumerate() {
            let mut descriptor = table.reborrow().get(i as u32);
            let place = gives.as_slice().len();
            let give = match sent.0 {
                What::Capability(give) => give,
                What::Import(number) => {
                    descriptor.set_receiver_hosted(number);
                    continue;
                }
                What::Numbered(number) | What::Given { number, .. } => {
                    descriptor.set_sender_hosted(number);
                    continue;
                }
                What::Object(badge) => {
                    if let Some(number) = hosting.as_mut().and_then(Hosting::number) {
                        *sent = Sent(What::Given { number, badge });
                        descriptor.set_sender_hosted(number);
                        continue;
                    }
                    mint(hosting, place, badge)?
                }
                What::Minted(badge) => mint(hosting, place, badge)?,
            };

            descriptor.set_none(());
            descriptor.set_attached_fd(place as u8);
            gives.push(give);
        }
        Ok(())
    }

    /// Write the fields into the finished message `words`: the builder has no
    /// way to.
    pub(crate) fn write_fields(&self, words: &mut [u64]) {
        for (i, &(field, _)) in self.fields.as_slice().iter().enumerate() {
            words[field] = value::capability(i as u32);
        }
        if let Some((field, start)) = self.opaque {
            words[field] = moved_root(words[start], start, field);
        }
    }
}

/// A capability to the server's object with `badge`, to be moved as the message's
/// number `place`.
fn mint(hosting: &Option<Hosting>, place: usize, badge: usize) -> Result<Give, Exception> {
    let hosting = hosting.as_ref();
    let hosting = hosting.expect("rpc: only an answer gives objects");
    Ok(Give::moved(hosting.mint(place, badge)?))
}
