//! What this program remembers of the other machine, and what it does for each side: the
//! main thread, which serves the capabilities that stand for the other machine's objects
//! (`stubs`), and hears between those calls what the other threads have (`work`).
//!
//! Nothing here waits for a server of sap's. One may be waiting for the other machine
//! itself, in a call that comes through here.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::serial_port;
use sap_line::{Decoder, Frame, Session};
use sap_process::parent;
use sap_remote::{
    CallId, Capability, Connection, Event as Remote, Import, Question, Target, Value,
};
use sap_rpc::{
    Answer, Answered, CALL_WORDS, Exception, Kind, Method, Object, Postponed, Request, Serve,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::notification;
use sap_rt::objects::Pool;
use sap_rt::println;
use sap_rt::queue::Queue;
use sap_rt::slots::OwnedSlot;
use sap_rt::sys::time;
use sap_rt::threads::Threads;
use sap_rt::timer::Alarm;
use sap_secure::Secure;

use crate::by_kernel;
use crate::held::{Held, Incoming, Number, Outgoing, Struct};
use crate::identity::Identity;
use crate::long_calls::LongCalls;
use crate::stubs::Stubs;
use crate::work::{Call, Done, Event, Job, Jobs};

/// The longest message the other machine may send, in words: more than any call within
/// sap takes, and little beside this program's memory.
const LONGEST: usize = 4096;

/// The most bytes sent by one call on the port: what a kernel message has room for,
/// besides the call's own words, and the params' two.
const MAX_WRITE: usize = (MAX_MESSAGE_LENGTH - CALL_WORDS - 2) * size_of::<u64>();

/// What the other threads have of this one's.
pub struct Shared {
    /// For this one.
    pub events: Arc<Queue<Event>>,
    /// For the one with the channel, and for those that call through the kernel.
    pub on_channel: Jobs<Job>,
    pub by_kernel: Jobs<Call>,
    /// For both, for long calls on other servers' objects.
    pub long_calls: Arc<LongCalls>,
    /// Signalled when what was read from the port is dealt with.
    pub was_received: usize,
}

pub struct Bridge {
    /// What the other machine is given.
    object: Arc<OwnedSlot>,
    identity: Identity,
    port: serial_port::Client<Object>,
    decoder: Decoder,
    /// A connection whose other end hasn't shown yet who it is.
    arriving: Option<Arriving>,
    /// Who is at the other end, if somebody is, and how many there were. Never beside
    /// `arriving`.
    client: Option<Client>,
    clients: u64,
    stubs: Stubs,

    shared: Arc<Shared>,
    threads: Threads,
    /// How many of the threads call through the kernel, and the calls for them that
    /// aren't done.
    callers: usize,
    calls: usize,
    /// The calls on each object that has one of those, by its address: they are made in
    /// order, and wait here for the one before.
    /// TODO: don't wait for an answer that the server gives later, once there is something
    /// to wait for on an object that has more methods.
    waiting: BTreeMap<usize, VecDeque<Call>>,

    /// The endpoint that the stubs are to.
    endpoint: usize,
    replies: Pool,
    /// For the answers to sap's callers.
    words: Vec<u64>,
    /// Signals when it is time to look for stubs that nobody has.
    alarm: Alarm,
    /// Then, if there are any, and how long it is from one time to the next.
    next_look: Option<u64>,
    interval: u64,
}

/// What this program needs from its start.
pub struct Start {
    pub object: OwnedSlot,
    pub identity: Identity,
    /// The serial port's capability.
    pub port: usize,
    pub endpoint: usize,
    pub shared: Arc<Shared>,
    /// One of these already calls through the kernel.
    pub threads: Threads,
    pub replies: Pool,
    /// A timer that signals this thread.
    pub timer: usize,
    /// Ticks per second of the clock.
    pub second: u64,
}

/// A connection on the line, and in it an encrypted one that isn't done with the handshake.
struct Arriving {
    session: Session,
    secure: Secure,
}

/// The program on the other machine: a connection on the line, in that an encrypted one,
/// and in that one of RPC.
struct Client {
    session: Session,
    secure: Secure,
    connection: Connection<Arc<Held>>,
    number: u64,
    /// The object it gives, for calls on this program's export.
    first: First,
    /// The callers that wait for its answers.
    callers: BTreeMap<Question, Postponed>,
}

/// The first object of the other machine.
enum First {
    /// Nobody has called it.
    Unasked,
    Asked(Question),
    Known(Import),
    /// It gives none.
    None(Exception),
}

impl Bridge {
    pub fn new(start: Start) -> Self {
        Bridge {
            object: Arc::new(start.object),
            identity: start.identity,
            port: serial_port::Client(Object::new(start.port)),
            decoder: Decoder::new(),
            arriving: None,
            client: None,
            clients: 0,
            stubs: Stubs::new(start.endpoint),
            shared: start.shared,
            threads: start.threads,
            callers: 1,
            calls: 0,
            waiting: BTreeMap::new(),
            endpoint: start.endpoint,
            replies: start.replies,
            words: vec![0; MAX_MESSAGE_LENGTH],
            alarm: Alarm::new(start.timer),
            next_look: None,
            interval: start.second,
        }
    }

    /// Take `bytes`, the next that came from the port.
    fn receive(&mut self, bytes: &[u8]) {
        for frame in self.decoder.take(bytes) {
            // Who opens a connection has the line now, whatever became of the last one.
            // TODO: have the port tell when the line is closed: whoever goes without a
            // goodbye has their capabilities held here until the next one comes.
            let is_clients = self.client.as_ref().is_some_and(|c| c.session.has(&frame));
            let arriving = self.arriving.as_ref();
            let is_known = is_clients || arriving.is_some_and(|a| a.session.has(&frame));
            if !is_known && !self.accept(&frame) {
                self.write(&Session::refuse(&frame));
                continue;
            }

            match self.arriving.take() {
                Some(arriving) => self.receive_arriving(arriving, frame),
                None => self.receive_frame(frame),
            }
        }
    }

    /// Begin the connection that `frame` opens, in place of the last one: whether it
    /// opens one.
    fn accept(&mut self, frame: &Frame) -> bool {
        let Some(session) = Session::accept(frame) else {
            return false;
        };
        self.end();
        self.arriving = Some(Arriving {
            session,
            secure: self.identity.accept(),
        });
        true
    }

    /// Act on `frame`, the next of the connection `arriving`, which has the line. Once the
    /// other end has shown who it is, and may be there, it is the client.
    fn receive_arriving(&mut self, mut arriving: Arriving, frame: Frame) {
        let Arriving { session, secure } = &mut arriving;
        let received = session.receive(frame).ok();
        let Some(Ok(content)) = received.map(|bytes| secure.receive(&bytes)) else {
            let end = session.end();
            return self.write(&end);
        };
        self.write(&encrypted(session, secure));

        let Some(other) = secure.other() else {
            self.arriving = Some(arriving);
            return;
        };
        if !self.identity.admits(other) {
            println!("somebody with the key {other} isn't let in");
            secure.send(&sap_remote::refusal("this machine isn't for you"));
            self.write(&encrypted(session, secure));
            let end = session.end();
            return self.write(&end);
        }

        self.clients += 1;
        let events = &self.shared.events;
        let first = Held::new(self.object.clone(), Number::Unasked, true, events);
        self.client = Some(Client {
            session: arriving.session,
            secure: arriving.secure,
            connection: Connection::new(first, LONGEST),
            number: self.clients,
            first: First::Unasked,
            callers: BTreeMap::new(),
        });
        self.receive_content(&content);
    }

    /// Act on `frame`, the next of the connection there is.
    fn receive_frame(&mut self, frame: Frame) {
        let Some(client) = &mut self.client else {
            return;
        };
        let bytes = match client.session.receive(frame) {
            Ok(bytes) => bytes,
            Err(error) => {
                if error == sap_line::Error::Lost {
                    println!("something was lost on the line");
                }
                return self.end();
            }
        };
        match client.secure.receive(&bytes) {
            Ok(content) => self.receive_content(&content),
            Err(error) => {
                println!("the other end is cut off: {error:?}");
                self.end();
            }
        }
    }

    /// Act on `content`, the next that the client says.
    fn receive_content(&mut self, content: &[u8]) {
        let Some(client) = &mut self.client else {
            return;
        };
        match client.connection.receive(content) {
            Ok(()) => self.act(),
            Err(sap_remote::Error::Ended) => self.end(),
            Err(error) => {
                println!("the other end is cut off: {error:?}");
                self.end();
            }
        }
    }

    /// Do what the other machine asks and answers, and send it what there is to send.
    fn act(&mut self) {
        while let Some(client) = &mut self.client
            && let Some(event) = client.connection.next_event()
        {
            match event {
                Remote::Called {
                    id,
                    object,
                    method,
                    params,
                } => self.start_call(id, object, method, params),
                Remote::Answered { question, result } => self.answer_caller(question, result),
            }
        }
        self.send();
    }

    /// Send the other machine what there is to send.
    fn send(&mut self) {
        let Some(client) = &mut self.client else {
            return;
        };
        let output = client.connection.take_output();
        client.secure.send(&output);
        let frames = encrypted(&mut client.session, &mut client.secure);
        self.write(&frames);
    }

    /// Write `bytes` to the port. If its driver fails, the other end finds something
    /// missing.
    /// TODO: from a thread of its own, as another end that doesn't read what it is sent
    /// keeps sap's callers waiting for as long.
    fn write(&mut self, bytes: &[u8]) {
        for piece in bytes.chunks(MAX_WRITE) {
            let mut words = [0; MAX_MESSAGE_LENGTH];
            let written = self
                .port
                .write(&mut words, |mut params, _| params.set_data(piece));
            if let Err(error) = written {
                println!("write to the port: {error:?}");
                return;
            }
        }
    }

    /// End the connection there is, if there is one. What it had of sap's objects goes,
    /// and what sap had of its own is nothing any more.
    fn end(&mut self) {
        if let Some(mut arriving) = self.arriving.take() {
            self.write(&arriving.session.end());
        }
        self.send();
        let Some(mut client) = self.client.take() else {
            return;
        };
        self.stubs.end();
        for caller in core::mem::take(&mut client.callers).into_values() {
            let reply = caller.exception(&mut self.words, &disconnected());
            self.replies.give_back(reply);
        }
        self.write(&client.session.end());
    }

    /// Have the call `id` of the other machine's made.
    fn start_call(
        &mut self,
        id: CallId,
        object: Arc<Held>,
        method: Method,
        params: Value<Arc<Held>>,
    ) {
        let params = self.outgoing(params);
        let Some(client) = &mut self.client else {
            return;
        };
        let params = match params {
            Ok(params) => params,
            Err(exception) => return client.connection.answer(id, Err(exception)),
        };

        let call = Call {
            connection: client.number,
            id,
            object,
            method,
            params,
        };
        if call.object.is_on_channel {
            self.shared.on_channel.queue.add(Job::Call(call));
            return;
        }
        match self.waiting.get_mut(&key(&call)) {
            Some(waiting) => waiting.push_back(call),
            None => {
                self.waiting.insert(key(&call), VecDeque::new());
                self.call_by_kernel(call);
            }
        }
    }

    /// Hand `call` to a thread that calls through the kernel.
    fn call_by_kernel(&mut self, call: Call) {
        self.calls += 1;
        // Otherwise all of them may be waiting for something.
        if self.calls > self.callers {
            let shared = self.shared.clone();
            let endpoint = self.endpoint;
            let run = move || {
                let Shared {
                    by_kernel,
                    long_calls,
                    events,
                    ..
                } = &*shared;
                by_kernel::work(by_kernel, long_calls, events, endpoint)
            };
            match self.threads.start(Box::new(run)) {
                Ok(()) => self.callers += 1,
                Err(error) => println!("no thread for a call, which waits: {error:?}"),
            }
        }
        self.shared.by_kernel.queue.add(call);
    }

    /// A call of the other machine's was made.
    fn finish_call(&mut self, done: Done) {
        let Done { call, results } = done;
        if !call.object.is_on_channel {
            self.calls -= 1;
            let waiting = self.waiting.get_mut(&key(&call));
            match waiting.and_then(VecDeque::pop_front) {
                Some(next) => self.call_by_kernel(next),
                None => drop(self.waiting.remove(&key(&call))),
            }
        }

        // It may have been for one that is gone.
        if let Some(client) = &mut self.client
            && client.number == call.connection
        {
            let results = results.map(|results| incoming(results, &self.stubs));
            client.connection.answer(call.id, results);
        }

        // What it brought may not be in use in sap any more.
        let sent = call.params.capabilities.iter();
        let badges = sent.filter_map(|(_, sent)| match sent {
            Outgoing::Stub { badge, .. } => Some(*badge),
            Outgoing::Held(_) => None,
        });
        let badges: Vec<u64> = badges.collect();
        drop(call.params);
        for badge in badges {
            let unused = self.stubs.delete_unused(badge);
            self.release(unused);
        }
        self.act();
    }

    /// Give back a use of each of `imports`.
    fn release(&mut self, imports: impl IntoIterator<Item = Import>) {
        if let Some(client) = &mut self.client {
            for import in imports {
                client.connection.release(import);
            }
        }
    }

    /// `value`, from the other machine, as it goes to an object of sap's or a caller
    /// there.
    fn outgoing(&mut self, value: Value<Arc<Held>>) -> Result<Struct<Outgoing>, Exception> {
        let mut capabilities = Vec::with_capacity(value.capabilities.len());
        let mut failed = None;
        for (word, capability) in value.capabilities {
            let import = match capability {
                Capability::Ours(held) => {
                    capabilities.push((word, Outgoing::Held(held)));
                    continue;
                }
                Capability::Theirs(import) => import,
            };

            if let Some(stub) = self.stubs.find(import) {
                // Which has a use of the object already.
                self.release([import]);
                capabilities.push((word, stub));
                continue;
            }
            match self.stubs.make(import) {
                Ok(stub) => capabilities.push((word, stub)),
                Err(exception) => {
                    self.release([import]);
                    failed = Some(exception);
                }
            }
        }
        match failed {
            Some(exception) => Err(exception),
            None => Ok(Struct {
                words: value.words,
                capabilities,
            }),
        }
    }

    /// The other machine has answered `question`.
    fn answer_caller(&mut self, question: Question, result: Result<Value<Arc<Held>>, Exception>) {
        let Some(client) = &mut self.client else {
            return;
        };
        if matches!(client.first, First::Asked(asked) if asked == question) {
            client.first = first(result);
            return;
        }

        let caller = client.callers.remove(&question);
        let caller = caller.expect("bridge: a question has a caller");
        let results = result.and_then(|value| self.outgoing(value));
        let reply = match results {
            Ok(results) => {
                let capabilities = results.capabilities.iter();
                let gives =
                    capabilities.map(|(word, sent)| (*word, sap_rpc::Give::copy(sent.slot())));
                let gives: Vec<_> = gives.collect();
                caller.opaque(&mut self.words, &results.words, &gives)
            }
            Err(exception) => caller.exception(&mut self.words, &exception),
        };
        self.replies.give_back(reply);
    }

    /// Pass on `request`, a call of sap's on an object of the other machine's: the
    /// question it became there.
    fn pass_on(&mut self, request: &Request<'_>) -> Result<Question, Exception> {
        let client = self.client.as_mut().ok_or_else(disconnected)?;
        let target = match self.stubs.import(request.badge) {
            Some(import) => Target::Import(import),
            None if parent::export_called(request.badge).is_some() => client.first()?,
            None => return Err(by_kernel::gone()),
        };

        let mut words = vec![0; request.length()];
        let mut capabilities = Vec::new();
        let length = request.opaque_params(&mut words, |field, word| {
            let events = &self.shared.events;
            if let Some(arrived) = Incoming::arrived(field, self.endpoint, events) {
                capabilities.push((word, arrived));
            }
            Ok(())
        })?;
        words.truncate(length);
        let params = Struct {
            words,
            capabilities,
        };

        let params = incoming(params, &self.stubs);
        Ok(client.connection.call(target, request.method, &params))
    }

    /// Look for stubs that nobody has any more, if it is time, and say when to look
    /// again.
    fn look_for_unused(&mut self) {
        let now = time();
        if self.next_look.is_some_and(|next| next <= now) {
            let unused = self.stubs.delete_all_unused();
            self.release(unused);
            self.send();
            self.next_look = None;
        }
        if self.next_look.is_none() && !self.stubs.is_empty() {
            let next = now + self.interval;
            self.alarm.signal_by(next).expect("bridge: its timer");
            self.next_look = Some(next);
        }
    }
}

impl Client {
    /// The first object of the other machine.
    fn first(&mut self) -> Result<Target, Exception> {
        match &self.first {
            First::Unasked => {
                let question = self.connection.ask_first();
                self.first = First::Asked(question);
                Ok(Target::Asked(question))
            }
            First::Asked(question) => Ok(Target::Asked(*question)),
            First::Known(import) => Ok(Target::Import(*import)),
            First::None(exception) => Err(*exception),
        }
    }
}

impl Serve for Bridge {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let Some(caller) = request.postpone() else {
            let reason = "a call that nobody waits for";
            return answer.exception(&Exception::failed(reason));
        };
        let answered = match self.pass_on(request) {
            Ok(question) => {
                if let Some(client) = &mut self.client {
                    client.callers.insert(question, caller);
                }
                answer.postponed()
            }
            Err(exception) => answer.exception(&exception),
        };
        self.send();
        answered
    }

    fn signalled(&mut self) {
        while let Some(event) = self.shared.events.try_take() {
            match event {
                Event::Received(bytes) => {
                    self.receive(&bytes);
                    let read_on = notification::signal(self.shared.was_received);
                    read_on.expect("bridge: signal");
                }
                Event::Done(done) => self.finish_call(done),
                Event::Unused(channel, import) => {
                    let release = Job::Release(channel, import);
                    self.shared.on_channel.queue.add(release);
                }
            }
        }
        self.look_for_unused();
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("bridge: a reply object")
    }
}

/// What to send over the line for what `secure` has to send: nothing if that is nothing, as
/// a frame without anything in it is a goodbye.
fn encrypted(session: &mut Session, secure: &mut Secure) -> Vec<u8> {
    let output = secure.take_output();
    if output.is_empty() {
        return output;
    }
    session.send(&output)
}

/// What orders the calls on an object: where it is.
fn key(call: &Call) -> usize {
    Arc::as_ptr(&call.object).addr()
}

/// `value`, from an object of sap's or a caller there, as it goes to the other machine.
fn incoming(value: Struct<Incoming>, stubs: &Stubs) -> Value<Arc<Held>> {
    let capabilities = value.capabilities.into_iter();
    let capabilities = capabilities.filter_map(|(word, incoming)| {
        let capability = match incoming {
            Incoming::Held(held) => Capability::Ours(held),
            // From a connection that is over, it is nothing.
            Incoming::Stub { badge, .. } => Capability::Theirs(stubs.import(badge)?),
        };
        Some((word, capability))
    });
    Value {
        words: value.words,
        capabilities: capabilities.collect(),
    }
}

/// The first object of the other machine, from what it answered.
fn first(result: Result<Value<Arc<Held>>, Exception>) -> First {
    let capability = result.map(|value| value.capabilities.into_iter().next());
    match capability {
        Ok(Some((_, Capability::Theirs(import)))) => First::Known(import),
        Ok(_) => First::None(Exception::failed("the other machine gives no object")),
        Err(exception) => First::None(exception),
    }
}

fn disconnected() -> Exception {
    Exception::new(Kind::Disconnected, "no other machine is connected")
}
