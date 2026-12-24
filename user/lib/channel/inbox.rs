//! Putting messages together: the records a channel takes from its ring,
//! each a message or a piece of one, copied into the channel's buffer until a
//! message is whole.

use sap_ring::{Consumer, Record, RingError, as_bytes};

use crate::capabilities::{Landing, MAX_CAPABILITIES, Received};
use crate::{Error, Header, KINDS, Message};

/// The size of a word of the buffer, in bytes.
const WORD: usize = size_of::<u64>();

/// The receiving half of a channel, after its ring.
pub struct Inbox<'b> {
    buffer: &'b mut [u64],
    state: State,
    /// Where capabilities land, on a channel that carries them.
    landing: Option<Landing>,
}

#[derive(Clone, Copy)]
enum State {
    /// Nothing, or a message already delivered.
    Empty,
    /// The first pieces of a message, with more to come.
    Partial(Assembled),
    /// A whole message, to deliver.
    Ready(Assembled),
    /// The other end broke the rules.
    Corrupt,
}

/// What the buffer holds of a message.
#[derive(Clone, Copy)]
struct Assembled {
    kind: u32,
    id: u64,
    /// Its length so far, in bytes; `None` once it was too long to hold.
    len: Option<usize>,
    /// The capabilities that came with it, once it is whole.
    capabilities: Received,
}

impl<'b> Inbox<'b> {
    pub fn new(buffer: &'b mut [u64], landing: Option<Landing>) -> Self {
        Inbox {
            buffer,
            landing,
            state: State::Empty,
        }
    }

    pub fn into_buffer(self) -> &'b mut [u64] {
        self.buffer
    }

    /// An error if the other end broke the rules.
    pub fn check(&self) -> Result<(), Error> {
        match self.state {
            State::Corrupt => Err(Error::Corrupt),
            _ => Ok(()),
        }
    }

    /// Remember that the other end broke the rules.
    pub fn fail(&mut self) -> Error {
        self.state = State::Corrupt;
        Error::Corrupt
    }

    /// Whether a whole message waits to be delivered.
    pub fn is_ready(&self) -> bool {
        matches!(self.state, State::Ready(_))
    }

    /// The whole message, if there is one. The buffer is free for the next
    /// when the caller is done with it.
    pub fn deliver(&mut self) -> Option<Message<'_>> {
        let State::Ready(message) = self.state else {
            return None;
        };
        self.state = State::Empty;
        let body = message.len.map(|len| &as_bytes(self.buffer)[..len]);
        Some(Message {
            kind: message.kind,
            id: message.id,
            body,
            capabilities: message.capabilities,
        })
    }

    /// Whether no message is begun: the next record starts one.
    pub fn is_empty(&self) -> bool {
        matches!(self.state, State::Empty)
    }

    /// The next record of `ring`, if there is one, left there.
    pub fn peek(&mut self, ring: &mut Consumer) -> Result<Option<Record>, Error> {
        self.check()?;
        ring.peek().map_err(|_| self.fail())
    }

    /// Take one record from `ring`, if there is one: whether there was. Only
    /// while no whole message waits.
    pub fn take(&mut self, ring: &mut Consumer) -> Result<bool, Error> {
        let begun = match self.state {
            State::Empty => None,
            State::Partial(message) => Some(message),
            State::Ready(_) => return Ok(false),
            State::Corrupt => return Err(Error::Corrupt),
        };

        // Its capabilities come out before the record is released: that is
        // what tells the sender their places are free.
        let Some(next) = self.peek(ring)? else {
            return Ok(false);
        };
        let header = Header::of(next.kind);
        let capabilities = self.take_capabilities(header)?;

        // Where the record's body goes: after the earlier pieces, whole words
        // each; nowhere once the message is too long.
        let len = begun.map_or(Some(0), |message| message.len);
        let space = match len {
            Some(len) => &mut self.buffer[len / WORD..],
            None => &mut [],
        };
        let (record, fits) = match ring.try_recv(space) {
            Ok(None) => return Ok(false),
            Ok(Some(record)) => (record, true),
            Err(RingError::TooLong(record)) => (record, false),
            Err(RingError::Corrupt) => return Err(self.fail()),
        };

        // The sender may have changed the record since; what counts is what
        // was acted on.
        if record.kind != next.kind {
            return Err(self.fail());
        }
        let Header { kind, more, .. } = header;
        let continues = begun.is_none_or(|first| (first.kind, first.id) == (kind, record.id));
        // A piece with more after it is whole words, and at least one, so
        // every piece brings the message closer to its end or its limit.
        let whole = !more || (record.len != 0 && record.len % WORD == 0);
        if kind == 0 || kind >= KINDS || !continues || !whole {
            return Err(self.fail());
        }

        let message = Assembled {
            kind,
            id: record.id,
            len: len.filter(|_| fits).map(|len| len + record.len),
            capabilities,
        };
        self.state = if more {
            State::Partial(message)
        } else {
            State::Ready(message)
        };
        Ok(true)
    }

    /// Delete what is left of the last message's capabilities.
    pub fn delete_capabilities(&mut self) {
        if let Some(landing) = &mut self.landing {
            landing.clear();
        }
    }

    /// Take the capabilities that come with a record, and delete what is left
    /// of the last message's. They come with a message's last piece.
    fn take_capabilities(&mut self, header: Header) -> Result<Received, Error> {
        let count = header.capabilities;
        self.delete_capabilities();
        if count == 0 {
            return Ok(Received::default());
        }
        match &mut self.landing {
            Some(landing) if count <= MAX_CAPABILITIES && !header.more => Ok(landing.take(count)),
            _ => Err(self.fail()),
        }
    }
}
