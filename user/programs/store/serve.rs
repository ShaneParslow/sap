//! The store's interfaces (`interfaces/system/store.capnp`), served from the
//! graph: which object a call is on is in the badge of the capability it came
//! through (`object`).

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::blob_capnp::blob as blob_methods;
use sap_interfaces::rpc::{blob, blob_writer, ref_, storage_account, storage_control};
use sap_interfaces::store_capnp::{
    blob_writer as writer_methods, ref_ as ref_methods, storage_account as account_methods,
    storage_control as control_methods,
};
use sap_process::parent;
use sap_rpc::{
    Answer, Answered, Exception, Field, Gives, Kind, MAX_CAPABILITIES, Request, Sent, Serve,
};
use sap_rt::channels::MAX_ANSWER;
use sap_rt::println;

use crate::graph::{Error, Graph};
use crate::memory::Memory;
use crate::object::{Object, is_temporary};
use crate::saved::{NoStore, Saved};
use crate::value::{self, Link, Value};

/// The store's exports, by their places in `store.capnp`.
const LASTING: usize = 0;
const TEMPORARY: usize = 1;

/// What the accounts under each of the two top ones may use together, in bytes.
#[derive(Clone, Copy)]
pub struct Limits {
    pub lasting: u64,
    pub temporary: u64,
}

/// The store, as `Listener::run_with` serves it.
pub struct Service {
    graph: Graph,
    temporary_limit: u64,
    /// Where the graph is saved; none if it is only in memory.
    saved: Option<Saved>,
    memory: Memory,
    /// Where the value of a write is while it is looked at.
    received: Box<[u64]>,
}

impl Service {
    /// With a new graph in memory.
    pub fn new(limits: Limits) -> Self {
        Service {
            graph: Graph::new(limits.lasting),
            temporary_limit: limits.temporary,
            memory: Memory::new(),
            saved: None,
            received: vec![0; MAX_ANSWER].into_boxed_slice(),
        }
    }

    /// Have the graph on the disk that `find` finds instead.
    pub fn open(
        &mut self,
        find: impl FnOnce() -> Result<(Saved, Graph), NoStore>,
    ) -> Result<(), NoStore> {
        let (saved, graph) = find()?;
        self.graph = graph;
        self.saved = Some(saved);
        self.keep_reserve();
        self.save_if_due();
        Ok(())
    }

    /// The object that a call with `badge` is on: a top account or a part of it, for a
    /// client of an export; none for a capability to a channel, which is to nothing.
    fn called(&mut self, badge: u64) -> Result<Option<Object>, Error> {
        let top = match parent::export_called(badge) {
            Some(LASTING) => self.graph.top(),
            Some(TEMPORARY) => self.temporary_top()?,
            Some(_) => return Ok(None),
            None => return Ok(Object::from_badge(badge)),
        };
        let part = parent::part_called(badge);
        if part != 0 && !self.graph.has_part(top, part) {
            self.memory.check()?;
        }
        Ok(Some(Object::Account(self.graph.part(top, part)?)))
    }

    /// The top account of what is temporary, which is made the first time.
    fn temporary_top(&mut self) -> Result<u64, Error> {
        if let Some(top) = self.graph.temporary_top() {
            return Ok(top);
        }
        self.memory.check()?;
        self.graph.make_temporary_top(self.temporary_limit)
    }

    /// Answer a call on the object that its badge says.
    fn answer(&mut self, request: &Request, answer: Answer) -> Answered {
        let object = match self.called(request.badge) {
            Ok(object) => object,
            Err(error) => return answer.exception(&error.into()),
        };
        match object {
            Some(object @ (Object::Ref(number) | Object::ReadOnlyRef(number))) => {
                let mut server = RefServer {
                    service: self,
                    number,
                    is_writable: matches!(object, Object::Ref(_)),
                };
                ref_::serve(&mut server, request, answer)
            }
            Some(Object::Account(number)) => {
                let mut server = AccountServer {
                    service: self,
                    number,
                };
                storage_account::serve(&mut server, request, answer)
            }
            Some(Object::Control(number)) => {
                let mut server = ControlServer {
                    service: self,
                    number,
                };
                storage_control::serve(&mut server, request, answer)
            }
            Some(Object::Blob(number)) => {
                let mut server = BlobServer {
                    service: self,
                    number,
                };
                blob::serve(&mut server, request, answer)
            }
            Some(Object::BlobWriter(number)) => {
                let mut server = WriterServer {
                    service: self,
                    number,
                };
                blob_writer::serve(&mut server, request, answer)
            }
            None => answer.exception(&Exception::failed("not an object of the store's")),
        }
    }

    /// Have the memory that a call and saving may need, as far as there is any.
    fn keep_reserve(&mut self) {
        let saved = self.saved.as_ref();
        let needed = saved.map_or(0, |saved| saved.memory(&self.graph));
        self.memory.keep_reserve(needed);
    }

    /// Save everything, if the object `number` is to be on a disk: whether it is.
    fn save(&mut self, number: u64) -> Result<bool, Exception> {
        if is_temporary(number) {
            return Ok(false);
        }
        self.keep_reserve();
        let Some(saved) = &mut self.saved else {
            return Ok(false);
        };
        if !self.memory.use_reserve_to_save() {
            return Err(Error::OutOfMemory.into());
        }
        let done = saved.save(&mut self.graph);
        done.map_err(|error| match error {
            sap_volume::Error::Full => Exception::new(Kind::Overloaded, "the disk is full"),
            sap_volume::Error::OutOfMemory => Error::OutOfMemory.into(),
            _ => Exception::failed("the disk fails"),
        })?;
        Ok(true)
    }

    /// Save everything if it is to be on a disk and it is time to.
    fn save_if_due(&mut self) {
        if let Some(saved) = &mut self.saved {
            let memory = &mut self.memory;
            saved.save_if_due(&mut self.graph, || memory.use_reserve_to_save());
        }
    }
}

impl Serve for Service {
    /// Answer a call on the store or one of its objects.
    fn call(&mut self, request: &Request, answer: Answer) -> Answered {
        self.keep_reserve();
        let answered = self.answer(request, answer);
        self.save_if_due();
        answered
    }

    /// There may be something to save since the last call.
    fn signalled(&mut self) {
        self.keep_reserve();
        self.save_if_due();
    }

    /// Nobody uses the store any more: save what changed since the last time, and exit.
    fn finish(&mut self) {
        let saved = self.save(self.graph.top());
        if let Err(error) = &saved {
            println!("the last changes aren't saved: {error:?}");
        }
        sap_rt::exit(saved.is_err() as usize)
    }
}

impl From<Error> for Exception {
    fn from(error: Error) -> Self {
        match error {
            Error::Gone => Exception::failed("it is gone from the store"),
            Error::OverLimit => {
                Exception::new(Kind::Overloaded, "over the limit of a storage account")
            }
            Error::OutOfMemory => Exception::new(Kind::Overloaded, "the store is out of memory"),
            Error::LimitTooHigh => Exception::failed("a limit above the account's own"),
            Error::Unsaved => Exception::failed("the store has to save first, and can't"),
            Error::TooDeep => Exception::failed("too many accounts under each other"),
            Error::Temporary => {
                Exception::failed("a capability to something temporary, in a lasting value")
            }
            Error::TooMuch => Exception::failed("more bytes than the blob is to have"),
            Error::Unfinished => Exception::failed("the blob doesn't have all its bytes yet"),
            Error::Finished => Exception::failed("the blob is finished"),
        }
    }
}

/// A ref, for one call.
struct RefServer<'a> {
    service: &'a mut Service,
    number: u64,
    is_writable: bool,
}

impl ref_::Server for RefServer<'_> {
    fn read(
        &mut self,
        request: &Request,
        _: ref_methods::read_params::Reader,
        mut results: ref_methods::read_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let graph = &self.service.graph;
        let Some(value) = graph.read(self.number)? else {
            return Ok(());
        };

        let longest = value::longest(request.room, value.links.len());
        if longest.is_none_or(|longest| value.words.len() > longest) {
            return Err(Exception::failed(
                "too long a value to read without a channel",
            ));
        }

        // Those whose objects are gone are left out.
        let mut capabilities = [None; MAX_CAPABILITIES];
        for (link, place) in value.links.iter().zip(&mut capabilities) {
            if graph.has(link.to) {
                *place = Some((link.word, sent(link.to)));
            }
        }

        results.set_hash(&value.hash);
        results.set_type(value.type_id);
        results.set_value_opaque(gives, &value.words, capabilities.into_iter().flatten());
        Ok(())
    }

    fn write(
        &mut self,
        request: &Request,
        params: ref_methods::write_params::Reader,
        mut results: ref_methods::write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        if !self.is_writable {
            return Err(Exception::failed("a ref that is only for reading"));
        }

        let Service {
            graph,
            memory,
            received,
            ..
        } = &mut *self.service;
        let old = graph.read(self.number)?;
        let current = old.map_or(&[][..], |value| &value.hash);
        if params.get_expected()? != current {
            results.set_hash(current);
            return Ok(());
        }

        // One that makes room for others has to work when there is no memory.
        let is_growth_possible = memory.check();
        memory.use_reserve()?;
        let value = received_value(request, params, received)?;
        if value.cost() > old.map_or(0, Value::cost) {
            is_growth_possible?;
        }
        let hash = value.hash;
        graph.write(self.number, value)?;
        results.set_written(true);
        results.set_hash(&hash);
        Ok(())
    }

    fn read_only(
        &mut self,
        _: &Request,
        _: ref_methods::read_only_params::Reader,
        mut results: ref_methods::read_only_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let object = Object::ReadOnlyRef(self.number);
        if !self.service.graph.has(object) {
            return Err(Error::Gone.into());
        }
        results.give_ref(gives, sent(object));
        Ok(())
    }

    fn save(
        &mut self,
        _: &Request,
        _: ref_methods::save_params::Reader,
        mut results: ref_methods::save_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_is_saved(self.service.save(self.number)?);
        Ok(())
    }
}

/// `object`, for an answer to give.
fn sent(object: Object) -> Sent {
    Sent::object(object.badge())
}

/// The value in the params of `write`, copied by way of `words`. Its
/// capabilities have to be the store's own, and it no longer than what its writer
/// could read the way it wrote it.
fn received_value(
    request: &Request,
    params: ref_methods::write_params::Reader,
    words: &mut [u64],
) -> Result<Value, Exception> {
    let mut links = Vec::new();
    let longest = value::longest(request.room, 0).unwrap_or(0);
    let words = &mut words[..longest];
    let len = params.value_opaque(request, words, |arrived, word| {
        // One that arrived may be in the value more than once.
        if links.len() == MAX_CAPABILITIES {
            return Err(Exception::failed("too many capabilities in a value"));
        }
        let to = saved_object(arrived)?;
        links.push(Link { word, to });
        Ok(())
    })?;
    let longest = value::longest(request.room, links.len());
    if longest.is_none_or(|longest| len > longest) {
        return Err(Exception::failed("too long a value"));
    }
    Ok(Value::new(params.get_type(), &words[..len], &links))
}

/// What the capability that arrived in a field is to, if it is one the store made
/// to an object.
fn saved_object(arrived: Option<Field>) -> Result<Object, Exception> {
    let badge = arrived.and_then(|arrived| arrived.own());
    badge
        .and_then(Object::from_badge)
        .filter(|object| !matches!(object, Object::BlobWriter(_)))
        .ok_or_else(|| Exception::failed("a capability that isn't to an object of the store's"))
}

/// A storage account, for one call.
struct AccountServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl storage_account::Server for AccountServer<'_> {
    fn root(
        &mut self,
        _: &Request,
        _: account_methods::root_params::Reader,
        mut results: account_methods::root_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let root = self.service.graph.root(self.number)?;
        results.give_ref(gives, sent(Object::Ref(root)));
        Ok(())
    }

    fn create(
        &mut self,
        _: &Request,
        _: account_methods::create_params::Reader,
        mut results: account_methods::create_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        self.service.memory.check()?;
        let created = self.service.graph.create(self.number)?;
        results.give_ref(gives, sent(Object::Ref(created)));
        Ok(())
    }

    fn usage(
        &mut self,
        _: &Request,
        _: account_methods::usage_params::Reader,
        mut results: account_methods::usage_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let (used, limit) = self.service.graph.usage(self.number)?;
        results.set_used(used);
        results.set_limit(limit);
        Ok(())
    }

    fn child(
        &mut self,
        _: &Request,
        params: account_methods::child_params::Reader,
        mut results: account_methods::child_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let Service { graph, memory, .. } = &mut *self.service;
        memory.check()?;
        let child = graph.child(self.number, params.get_limit())?;
        results.give_account(gives, sent(Object::Account(child)));
        results.give_control(gives, sent(Object::Control(child)));
        Ok(())
    }

    fn create_blob(
        &mut self,
        _: &Request,
        params: account_methods::create_blob_params::Reader,
        mut results: account_methods::create_blob_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let Service { graph, memory, .. } = &mut *self.service;
        memory.check()?;
        let created = graph.create_blob(self.number, params.get_size())?;
        results.give_writer(gives, sent(Object::BlobWriter(created)));
        Ok(())
    }

    fn collect(
        &mut self,
        _: &Request,
        _: account_methods::collect_params::Reader,
        _: account_methods::collect_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Ok(self.service.graph.collect(self.number)?)
    }

    fn save(
        &mut self,
        _: &Request,
        _: account_methods::save_params::Reader,
        mut results: account_methods::save_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_is_saved(self.service.save(self.number)?);
        Ok(())
    }
}

/// A blob, for one call.
struct BlobServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl blob::Server for BlobServer<'_> {
    fn describe(
        &mut self,
        _: &Request,
        _: blob_methods::describe_params::Reader,
        mut results: blob_methods::describe_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let blob = self.service.graph.blob(self.number)?;
        results.set_size(blob.size);
        results.set_hash(&blob.hash);
        Ok(())
    }

    fn read(
        &mut self,
        request: &Request,
        params: blob_methods::read_params::Reader,
        mut results: blob_methods::read_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        /// The words of the results besides the data.
        const RESULTS_WORDS: usize = 1;
        let blob = self.service.graph.blob(self.number)?;
        let room = request.room.saturating_sub(RESULTS_WORDS) * size_of::<u64>();
        let length = room.min(usize::try_from(params.get_length()).unwrap_or(usize::MAX));
        results.set_data(blob.read(params.get_offset(), length));
        Ok(())
    }
}

/// A blob's writer, for one call.
struct WriterServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl blob_writer::Server for WriterServer<'_> {
    fn write(
        &mut self,
        _: &Request,
        params: writer_methods::write_params::Reader,
        _: writer_methods::write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let Service { graph, memory, .. } = &mut *self.service;
        memory.check()?;
        Ok(graph.write_blob(self.number, params.get_data()?)?)
    }

    fn finish(
        &mut self,
        _: &Request,
        _: writer_methods::finish_params::Reader,
        mut results: writer_methods::finish_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let hash = self.service.graph.finish_blob(self.number)?;
        results.give_blob(gives, sent(Object::Blob(self.number)));
        results.set_hash(&hash);
        Ok(())
    }
}

/// An account's control, for one call.
struct ControlServer<'a> {
    service: &'a mut Service,
    number: u64,
}

impl storage_control::Server for ControlServer<'_> {
    fn end(
        &mut self,
        _: &Request,
        _: control_methods::end_params::Reader,
        _: control_methods::end_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Ok(self.service.graph.end(self.number)?)
    }
}
