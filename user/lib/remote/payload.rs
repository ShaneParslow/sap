//! Params and results: copied out of the messages they came in, and into those that this
//! end sends. A message has beside them a table that says what their capabilities are to.

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::Builder;
use sap_message::rpc_capnp::{cap_descriptor, message, payload};
use sap_message::{Segment, value};

use crate::tables::Exports;
use crate::{Capability, Connection, Import, Stop, Value, stream};

/// Which pointer field of a `Payload` its content is.
const CONTENT: usize = 0;

/// The words of any message this end sends, but for a value and its table of
/// capabilities; and of an entry there.
pub const SMALL: usize = 32;
const DESCRIPTOR: usize = 2;

/// What the capabilities that came with a value are to, by the index the value has for
/// them. Null ones are none.
type Table<Object> = Vec<Option<Capability<Object>>>;

impl<Object: Clone> Connection<Object> {
    /// A copy of the params or results `payload`, in the message with `segments`. Its
    /// uses of the other machine's objects are new ones.
    ///
    /// If something in it isn't there yet, nothing has changed, so that it can be read
    /// again. If it is refused, its uses are given back.
    pub(crate) fn read(
        &mut self,
        segments: &[&[u64]],
        payload: payload::Reader,
    ) -> Result<Value<Object>, Stop> {
        let table = self.take_table(payload)?;
        let value = copy(segments, payload, &table);

        // Each entry was sent once, however many times the value has it.
        if let Ok(value) = &value {
            for (_, capability) in &value.capabilities {
                self.retain(capability);
            }
        }
        for capability in table.iter().flatten() {
            self.give_back(capability);
        }
        value
    }

    /// What the capabilities in the table of `payload` are to, none for null ones. Those of
    /// the other machine's have a use each.
    fn take_table(&mut self, payload: payload::Reader) -> Result<Table<Object>, Stop> {
        let descriptors = payload.get_cap_table()?;
        for descriptor in descriptors {
            if let cap_descriptor::ReceiverAnswer(promised) = descriptor.which()?
                && let Err(Stop::Later(question)) = self.promised(promised?)
            {
                return Err(Stop::Later(question));
            }
        }

        let mut table = Vec::new();
        let mut refused = None;
        for descriptor in descriptors {
            match self.described(descriptor) {
                Ok(capability) => table.push(capability),
                Err(Stop::Refused(exception)) => refused = Some(exception),
                Err(stop) => return Err(stop),
            }
        }
        let Some(exception) = refused else {
            return Ok(table);
        };
        for capability in table.iter().flatten() {
            self.give_back(capability);
        }
        Err(exception.into())
    }

    /// What a capability is to, with a use of its own; none if it is null.
    fn described(
        &mut self,
        descriptor: cap_descriptor::Reader,
    ) -> Result<Option<Capability<Object>>, Stop> {
        let import = match descriptor.which()? {
            cap_descriptor::None(()) => return Ok(None),
            cap_descriptor::ReceiverHosted(number) => {
                return Ok(Some(Capability::Ours(self.exports.get(number)?)));
            }
            cap_descriptor::ReceiverAnswer(promised) => {
                let capability = self.promised(promised?)?;
                self.retain(&capability);
                return Ok(Some(capability));
            }
            // A promise is called as the object that it will be: the other machine passes
            // the calls on.
            cap_descriptor::SenderHosted(number) | cap_descriptor::SenderPromise(number) => {
                Import(number)
            }
            // What stands for an object of a third machine's is hosted by the other one.
            cap_descriptor::ThirdPartyHosted(third) => Import(third?.get_vine_id()),
        };
        self.imports.receive(import);
        Ok(Some(Capability::Theirs(import)))
    }

    /// One more use of `capability`, which there is a use of.
    pub(crate) fn retain(&mut self, capability: &Capability<Object>) {
        if let Capability::Theirs(import) = capability {
            self.imports.retain(*import);
        }
    }

    /// Give back a use of `capability`, if it is the other machine's.
    fn give_back(&mut self, capability: &Capability<Object>) {
        if let Capability::Theirs(import) = capability {
            self.release(*import);
        }
    }

    /// Give back the uses of the other machine's objects among `capabilities`.
    pub(crate) fn release_all(&mut self, capabilities: &[(usize, Capability<Object>)]) {
        for (_, capability) in capabilities {
            self.give_back(capability);
        }
    }

    /// Give back one use of `import`. Without any, the other machine need not keep it.
    pub fn release(&mut self, import: Import) {
        let count = self.imports.release(import);
        if count == 0 {
            return;
        }
        self.send(SMALL, |message| {
            let mut release = message.init_release();
            release.set_id(import.0);
            release.set_reference_count(count);
        });
    }

    /// Send `value` in the message that `build` begins, where it returns. The numbers by
    /// which the other machine has this one's objects in it.
    pub(crate) fn send_value(
        &mut self,
        value: &Value<Object>,
        build: impl for<'m> FnOnce(message::Builder<'m>) -> payload::Builder<'m>,
    ) -> Vec<u32> {
        let mut exported = Vec::new();
        let size = SMALL + value.words.len() + value.capabilities.len() * DESCRIPTOR;
        // The words of the message that its content is at, and is a pointer to.
        let (mut start, mut field) = (0, 0);
        let mut words = write(size, |message| {
            let mut payload = build(message);
            let count = value.capabilities.len() as u32;
            let mut table = payload.reborrow().init_cap_table(count);
            for (i, (_, capability)) in value.capabilities.iter().enumerate() {
                let entry = table.reborrow().get(i as u32);
                describe(entry, capability, &mut self.exports, &mut exported);
            }

            start = value::place(payload.reborrow().init_content(), &value.words);
            let content = value::pointers(payload.into_reader());
            field = content[CONTENT * size_of::<u64>()..].as_ptr().addr();
        });

        let first = words.as_ptr().addr();
        let start = (start - first) / size_of::<u64>();
        let field = (field - first) / size_of::<u64>();
        words[field] = value::moved_root(value.words[0], start, field);
        for (index, (word, _)) in value.capabilities.iter().enumerate() {
            // The value may be a capability itself.
            let word = if *word == 0 { field } else { start + word };
            words[word] = value::capability(index as u32);
        }
        stream::append(&mut self.output, &words);
        exported
    }

    /// Send the message that `build` writes, which takes at most `size` words.
    pub(crate) fn send(&mut self, size: usize, build: impl FnOnce(message::Builder)) {
        let words = write(size, build);
        stream::append(&mut self.output, &words);
    }
}

/// The value in `payload`, in the message with `segments`, whose table of capabilities is
/// `table`.
fn copy<Object: Clone>(
    segments: &[&[u64]],
    payload: payload::Reader,
    table: &[Option<Capability<Object>>],
) -> Result<Value<Object>, Stop> {
    let mut capabilities = Vec::new();
    let mut take = |index: u32, word: usize| {
        let entry = table.get(index as usize).ok_or(value::Error::Malformed)?;
        if let Some(capability) = entry {
            capabilities.push((word, capability.clone()));
        }
        Ok::<_, Stop>(())
    };

    let field = value::place_of(segments, payload, CONTENT);
    let word = field.as_ref().map_or(0, |at| segments[at.segment][at.word]);
    let words = match field {
        // The object to begin with is a capability by itself.
        Some(_) if word & 0xffff_ffff == value::CAPABILITY => {
            take((word >> 32) as u32, 0)?;
            vec![0]
        }
        Some(field) if word != 0 => {
            // As long as the message, unless it has something more than once.
            let mut words = vec![0; segments.iter().map(|words| words.len()).sum()];
            let length = value::copy(segments, field, &mut words, take)?;
            words.truncate(length);
            words
        }
        // Left out, which is the same as a struct with nothing in it.
        _ => vec![value::EMPTY_STRUCT],
    };
    Ok(Value {
        words,
        capabilities,
    })
}

/// Write into `entry` what `capability` is to. One of this machine's objects gets a number
/// from `exports`, which is added to `exported`.
fn describe<Object: Clone>(
    mut entry: cap_descriptor::Builder,
    capability: &Capability<Object>,
    exports: &mut Exports<Object>,
    exported: &mut Vec<u32>,
) {
    match capability {
        Capability::Ours(object) => {
            let number = exports.add(object.clone());
            entry.set_sender_hosted(number);
            exported.push(number);
        }
        Capability::Theirs(import) => entry.set_receiver_hosted(import.0),
    }
}

/// The words of the message that `build` writes, which are at most `size`. They stay
/// where they were written.
pub fn write(size: usize, build: impl FnOnce(message::Builder)) -> Vec<u64> {
    let mut words = vec![0; size];
    let mut message = Builder::new(Segment::new(&mut words));
    build(message.init_root());
    let length = message.get_segments_for_output()[0].len() / size_of::<u64>();
    drop(message);

    words.truncate(length);
    words
}
