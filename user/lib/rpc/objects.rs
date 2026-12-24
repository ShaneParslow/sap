//! The objects of a connection, at the server's end of its channel: what each
//! number is that the client calls or passes instead of a capability
//! (`interfaces/system/connection.capnp`).
//!
//! A number is never more than the capability it stands for. One that the client
//! brought (`adopt`) stays here as the capability itself, and is looked at each
//! time the number is used: when whoever gave it to the client revokes it, it is
//! gone from here too. One that the server gave in an answer is only a badge,
//! as nobody has a capability to revoke.

use sap_process::parent;
use sap_sys::abi::rights;
use sap_sys::cnode::SlotRef;

use crate::capabilities::Sent;
use crate::connection_capnp::connection as methods;
use crate::exception::{Exception, Kind};
use crate::message::{Answer, Answered, Request};

/// The id of the interface `Connection`.
pub(crate) const INTERFACE: u64 = 0x9a51_c8a5_3b0d_7e11;
/// Its methods' ordinals.
pub(crate) const ADOPT: u16 = 0;
pub(crate) const CAPABILITY: u16 = 1;

/// What a client's capability to an object may do: call it, with and for
/// capabilities.
const CLIENT_RIGHTS: usize = rights::WRITE | rights::GRANT | rights::GRANT_REPLY;

/// How many numbers a connection has at most.
pub const MAX_OBJECTS: usize = u64::BITS as usize;

/// What a number of a connection is.
#[derive(Clone, Copy, Debug)]
pub enum Entry {
    /// The capability in this number's slot.
    Adopted,
    /// The object whose capabilities have this badge.
    Given(usize),
}

/// The numbers of a connection that aren't used: number `n` is bit `n - 1`.
#[derive(Clone, Copy)]
struct Unused(u64);

impl Unused {
    fn first(self) -> Option<u32> {
        (self.0 != 0).then(|| self.0.trailing_zeros() + 1)
    }

    fn add(&mut self, number: u32) {
        self.0 |= 1 << (number - 1);
    }

    fn remove(&mut self, number: u32) {
        self.0 &= !(1 << (number - 1));
    }
}

/// The numbers of one connection: as many as it has entries, from 1.
pub struct Objects<'b> {
    entries: &'b mut [Option<Entry>],
    unused: Unused,
    /// The process's root CNode, and in it the slot of number 1's capability, if
    /// it was adopted; those of the others follow.
    space: usize,
    first: usize,
}

impl<'b> Objects<'b> {
    /// None yet, with a number for each of `entries`, `MAX_OBJECTS` at most, and
    /// as many empty slots of the root CNode `space` from `first`.
    pub fn new(entries: &'b mut [Option<Entry>], space: usize, first: usize) -> Self {
        assert!(entries.len() <= MAX_OBJECTS, "rpc: too many numbers");
        entries.fill(None);
        let mut unused = Unused(0);
        for number in 1..=entries.len() as u32 {
            unused.add(number);
        }
        Objects {
            entries,
            unused,
            space,
            first,
        }
    }

    /// No numbers: capabilities stay capabilities.
    pub fn none() -> Self {
        Objects::new(&mut [], 0, 0)
    }

    /// The slot of `number`, one of these, for its capability.
    fn slot(&self, number: u32) -> SlotRef {
        SlotRef::new(self.space, self.first + number as usize - 1)
    }

    /// Its entry, if it is one of these.
    fn entry(&self, number: u32) -> Option<Entry> {
        let index = (number as usize).checked_sub(1)?;
        *self.entries.get(index)?
    }

    /// The badge of the object `number` is, an object of the server that
    /// receives on `endpoint`. None if it is nothing, or not any more.
    pub(crate) fn badge(&self, number: u32, endpoint: usize) -> Option<usize> {
        match self.entry(number)? {
            Entry::Given(badge) => Some(badge),
            Entry::Adopted => self.slot(number).badge_on(endpoint).ok().flatten(),
        }
    }

    /// `number`, one that wasn't used, is now what `entry` says.
    fn set(&mut self, number: u32, entry: Entry) {
        self.unused.remove(number);
        self.entries[number as usize - 1] = Some(entry);
    }

    /// `number`, one that wasn't used, is now the object with `badge`.
    pub(crate) fn give(&mut self, number: u32, badge: usize) {
        self.set(number, Entry::Given(badge));
    }

    /// The client doesn't use `number` any more.
    pub(crate) fn release(&mut self, number: u32) {
        if let Some(Entry::Adopted) = self.entry(number) {
            let _ = self.slot(number).delete();
        }
        let index = (number as usize).checked_sub(1);
        if let Some(entry) = index.and_then(|index| self.entries.get_mut(index)) {
            *entry = None;
            self.unused.add(number);
        }
    }

    /// What `Objects::new` got its entries in.
    pub fn into_entries(self) -> &'b mut [Option<Entry>] {
        self.entries
    }

    /// The client is gone: all numbers are unused again.
    pub fn clear(&mut self) {
        for number in 1..=self.entries.len() as u32 {
            self.release(number);
        }
    }

    /// Answer `request`, a call on the connection itself, to the server that
    /// receives on `endpoint`.
    pub(crate) fn serve(
        &mut self,
        endpoint: usize,
        request: &Request<'_>,
        answer: Answer<'_>,
    ) -> Answered {
        match request.method.ordinal {
            ADOPT => answer.results::<methods::adopt_results::Owned>(|results, gives| {
                let params = request.params::<methods::adopt_params::Owned>()?;
                let arrived = request.capabilities().get(params, 0);
                let arrived = arrived.ok_or_else(|| Exception::failed("no capability"))?;
                let number = self.adopt(endpoint, arrived)?;
                gives.set(results.into_reader(), 0, Sent::numbered(number));
                Ok(())
            }),

            CAPABILITY => answer.results::<methods::capability_results::Owned>(|results, gives| {
                let params = request.params::<methods::capability_params::Owned>()?;
                let number = request.capabilities().number(params, 0);
                match number.and_then(|number| self.entry(number)) {
                    Some(Entry::Given(badge)) => {
                        gives.set(results.into_reader(), 0, Sent::minted(badge));
                        Ok(())
                    }
                    Some(Entry::Adopted) => {
                        Err(Exception::failed("the client brought its capability"))
                    }
                    None => Err(Exception::failed("not an object of the connection's")),
                }
            }),

            _ => answer.exception(&Exception::unimplemented()),
        }
    }

    /// A number for the capability in slot `arrived`, which it takes.
    fn adopt(&mut self, endpoint: usize, arrived: usize) -> Result<u32, Exception> {
        let arrived = SlotRef::new(self.space, arrived);
        let sender = arrived.sender_on(endpoint).ok().flatten();
        let sender = sender.ok_or_else(|| Exception::failed("not a capability to this server"))?;
        if sender.badge >= parent::CONNECTION_BADGES {
            return Err(Exception::failed("a capability to a connection"));
        }
        // Whoever left them out didn't want capabilities to go this way, and
        // calls through the channel could bring some.
        if sender.rights & CLIENT_RIGHTS != CLIENT_RIGHTS {
            return Err(Exception::failed("a capability that can't pass others"));
        }

        let number = self.unused.first();
        let number =
            number.ok_or_else(|| Exception::new(Kind::Overloaded, "too many objects in use"))?;
        let kept = self.slot(number).move_from(arrived);
        kept.map_err(|_| Exception::failed("couldn't keep the capability"))?;
        self.set(number, Entry::Adopted);
        Ok(number)
    }
}

/// Makes what an answer gives of the server's own objects: numbers of the
/// caller's connection, or capabilities, if it has none left or no connection.
#[derive(Clone, Copy)]
pub(crate) struct Hosting {
    /// What to make capabilities from, and where: `MAX_CAPABILITIES` slots from
    /// `outgoing` in the root CNode `space`, or 0 if the server gives none.
    pub endpoint: usize,
    pub space: usize,
    pub outgoing: usize,
    /// Numbers that may be given.
    numbers: Unused,
}

impl Hosting {
    /// With the unused numbers of `objects`, the caller's connection's.
    pub fn new(
        endpoint: usize,
        space: usize,
        outgoing: usize,
        objects: Option<&Objects<'_>>,
    ) -> Self {
        Hosting {
            endpoint,
            space,
            outgoing,
            numbers: objects.map_or(Unused(0), |objects| objects.unused),
        }
    }

    /// One of the numbers that may be given, which then no longer may.
    pub fn number(&mut self) -> Option<u32> {
        let number = self.numbers.first()?;
        self.numbers.remove(number);
        Some(number)
    }

    /// Make a capability to the object with `badge` in outgoing slot `i`.
    pub fn mint(&self, i: usize, badge: usize) -> Result<usize, Exception> {
        assert!(
            self.outgoing != 0,
            "rpc: a server without slots to give from"
        );
        let made = self.outgoing + i;
        let to = SlotRef::new(self.space, made);
        // There may be one from an answer that ended as an exception.
        to.delete()
            .and_then(|()| {
                let endpoint = SlotRef::new(self.space, self.endpoint);
                to.mint_from(endpoint, CLIENT_RIGHTS, badge)
            })
            .map_err(|_| Exception::failed("making a capability"))?;
        Ok(made)
    }
}
