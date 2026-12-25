//! What this program remembers of the other machines, and what it does for each side: the
//! main thread, which serves the capabilities that stand for the other machines' objects
//! (`stubs`), and hears between those calls what the other threads have (`work`), and what
//! the machines say (`transports`).
//!
//! Nothing here waits for a server of sap's. One may be waiting for the other machine
//! itself, in a call that comes through here.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use sap_process::parent;
use sap_remote::{
    CallId, Capability, Connection, Event as Remote, Import, Question, Target, Value,
};
use sap_rpc::{Answer, Answered, Exception, Kind, Method, Postponed, Request, Serve};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::notification;
use sap_rt::objects::Pool;
use sap_rt::println;
use sap_rt::queue::Queue;
use sap_rt::slots::OwnedSlot;
use sap_rt::sys::time;
use sap_rt::threads::Threads;
use sap_rt::timer::Alarm;

use crate::by_kernel;
use crate::held::{Held, Incoming, Number, Outgoing, Struct};
use crate::long_calls::LongCalls;
use crate::stubs::Stubs;
use crate::transports::{Heard, Transports};
use crate::work::{Call, Done, Event, Job, Jobs};

/// The longest message the other machine may send, in words: more than any call within
/// sap takes, and little beside this program's memory.
const LONGEST: usize = 4096;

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

pub struct Bridge<'b> {
    /// What the other machines are given.
    object: Arc<OwnedSlot>,
    transports: Transports<'b>,
    /// The other machines that are connected, by the numbers of their connections.
    clients: BTreeMap<u64, Client>,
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
    /// Signals when it is time to look for stubs that nobody has, and for connections whose
    /// other end doesn't say who it is.
    alarm: Alarm,
    /// Then, if there are any, and how long it is from one time to the next.
    next_look: Option<u64>,
    interval: u64,
}

/// What this program needs from its start.
pub struct Start<'b> {
    pub object: OwnedSlot,
    pub transports: Transports<'b>,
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

/// Another machine that is connected.
struct Client {
    connection: Connection<Arc<Held>>,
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

impl<'b> Bridge<'b> {
    pub fn new(start: Start<'b>) -> Self {
        Bridge {
            object: Arc::new(start.object),
            transports: start.transports,
            clients: BTreeMap::new(),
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

    /// Act on what was heard from other machines, in order.
    fn hear(&mut self, heard: Vec<Heard>) {
        for heard in heard {
            match heard {
                Heard::Client(number) => self.add_client(number),
                Heard::Content(number, content) => self.receive(number, &content),
                Heard::Gone(number) => self.forget(number),
            }
        }
    }

    /// The machine at the other end of connection `number` is let in.
    fn add_client(&mut self, number: u64) {
        let events = &self.shared.events;
        let first = Held::new(self.object.clone(), Number::Unasked, true, events);
        let client = Client {
            connection: Connection::new(first, LONGEST),
            first: First::Unasked,
            callers: BTreeMap::new(),
        };
        self.clients.insert(number, client);
    }

    /// Act on `content`, the next that client `number` says.
    fn receive(&mut self, number: u64, content: &[u8]) {
        let Some(client) = self.clients.get_mut(&number) else {
            return;
        };
        match client.connection.receive(content) {
            Ok(()) => self.act(number),
            Err(sap_remote::Error::Ended) => self.end(number),
            Err(error) => {
                println!("the other end is cut off: {error:?}");
                self.end(number);
            }
        }
    }

    /// Do what client `number` asks and answers, and send it what there is to send.
    fn act(&mut self, number: u64) {
        while let Some(client) = self.clients.get_mut(&number)
            && let Some(event) = client.connection.next_event()
        {
            match event {
                Remote::Called {
                    id,
                    object,
                    method,
                    params,
                } => {
                    let source = (number, id);
                    self.start_call(source, object, method, params);
                }
                Remote::Answered { question, result } => {
                    self.answer_caller(number, question, result);
                }
            }
        }
        self.send(number);
    }

    /// Send client `number` what there is to send.
    fn send(&mut self, number: u64) {
        if let Some(client) = self.clients.get_mut(&number) {
            let output = client.connection.take_output();
            self.transports.send(number, &output);
        }
    }

    /// End the connection to client `number`, once everything is sent.
    fn end(&mut self, number: u64) {
        if let Some(client) = self.clients.get_mut(&number) {
            let output = client.connection.take_output();
            self.transports.end(number, &output);
        }
        self.forget(number);
    }

    /// Client `number` isn't connected any more. What it had of sap's objects goes, and what
    /// sap had of its own is nothing any more.
    fn forget(&mut self, number: u64) {
        let Some(mut client) = self.clients.remove(&number) else {
            return;
        };
        self.stubs.end(number);
        for caller in core::mem::take(&mut client.callers).into_values() {
            let reply = caller.exception(&mut self.words, &disconnected());
            self.replies.give_back(reply);
        }
    }

    /// Have a call of another machine's made: which client's, and which of its calls, is
    /// `source`.
    fn start_call(
        &mut self,
        (number, id): (u64, CallId),
        object: Arc<Held>,
        method: Method,
        params: Value<Arc<Held>>,
    ) {
        let params = self.outgoing(number, params);
        let Some(client) = self.clients.get_mut(&number) else {
            return;
        };
        let params = match params {
            Ok(params) => params,
            Err(exception) => return client.connection.answer(id, Err(exception)),
        };

        let call = Call {
            connection: number,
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
        let number = call.connection;
        if let Some(client) = self.clients.get_mut(&number) {
            let events = &self.shared.events;
            let results = results.map(|results| incoming(results, number, &self.stubs, events));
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
        self.act(number);
    }

    /// Give back a use of each of `imports`, which are of those clients.
    fn release(&mut self, imports: impl IntoIterator<Item = (u64, Import)>) {
        for (number, import) in imports {
            if let Some(client) = self.clients.get_mut(&number) {
                client.connection.release(import);
            }
        }
    }

    /// `value`, from client `number`, as it goes to an object of sap's or a caller there.
    fn outgoing(
        &mut self,
        number: u64,
        value: Value<Arc<Held>>,
    ) -> Result<Struct<Outgoing>, Exception> {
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

            if let Some(stub) = self.stubs.find(number, import) {
                // Which has a use of the object already.
                self.release([(number, import)]);
                capabilities.push((word, stub));
                continue;
            }
            match self.stubs.make(number, import) {
                Ok(stub) => capabilities.push((word, stub)),
                Err(exception) => {
                    self.release([(number, import)]);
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

    /// Client `number` has answered `question`.
    fn answer_caller(
        &mut self,
        number: u64,
        question: Question,
        result: Result<Value<Arc<Held>>, Exception>,
    ) {
        let Some(client) = self.clients.get_mut(&number) else {
            return;
        };
        if matches!(client.first, First::Asked(asked) if asked == question) {
            client.first = first(result);
            return;
        }

        let caller = client.callers.remove(&question);
        let caller = caller.expect("bridge: a question has a caller");
        let results = result.and_then(|value| self.outgoing(number, value));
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

    /// Pass on `request`, a call of sap's on an object of another machine's: the client, and
    /// the question it became there. This program's export is the first object of whoever
    /// connected last.
    fn pass_on(&mut self, request: &Request<'_>) -> Result<(u64, Question), Exception> {
        let (number, target) = match self.stubs.object(request.badge) {
            Some((number, import)) => (number, Target::Import(import)),
            None if parent::export_called(request.badge).is_some() => {
                let last = self.clients.last_entry();
                let mut last = last.ok_or_else(disconnected)?;
                (*last.key(), last.get_mut().first()?)
            }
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

        let client = self.clients.get_mut(&number).ok_or_else(disconnected)?;
        let params = incoming(params, number, &self.stubs, &self.shared.events);
        let question = client.connection.call(target, request.method, &params);
        Ok((number, question))
    }

    /// Look for stubs that nobody has any more, and for connections whose other end says
    /// nothing, if it is time, and say when to look again.
    fn look_for_unused(&mut self) {
        let now = time();
        if self.next_look.is_some_and(|next| next <= now) {
            let unused = self.stubs.delete_all_unused();
            let clients: Vec<u64> = unused.iter().map(|&(number, _)| number).collect();
            self.release(unused);
            for number in clients {
                self.send(number);
            }
            self.transports.end_silent();
            self.next_look = None;
        }
        let is_needed = !self.stubs.is_empty() || self.transports.is_somebody_arriving();
        if self.next_look.is_none() && is_needed {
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

impl Serve for Bridge<'_> {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        let Some(caller) = request.postpone() else {
            let reason = "a call that nobody waits for";
            return answer.exception(&Exception::failed(reason));
        };
        let answered = match self.pass_on(request) {
            Ok((number, question)) => {
                if let Some(client) = self.clients.get_mut(&number) {
                    client.callers.insert(question, caller);
                }
                self.send(number);
                answer.postponed()
            }
            Err(exception) => answer.exception(&exception),
        };
        self.transports.go_on();
        answered
    }

    fn signalled(&mut self) {
        while let Some(event) = self.shared.events.try_take() {
            match event {
                Event::Received(bytes) => {
                    let heard = self.transports.take_from_line(&bytes);
                    self.hear(heard);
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
        let heard = self.transports.take_from_sockets();
        self.hear(heard);
        self.look_for_unused();
        self.transports.go_on();
    }

    fn sleeps(&mut self) -> bool {
        self.transports.sleeps()
    }

    fn woke(&mut self, signals: u64) {
        self.transports.woke(signals);
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("bridge: a reply object")
    }
}

/// What orders the calls on an object: where it is.
fn key(call: &Call) -> usize {
    Arc::as_ptr(&call.object).addr()
}

/// `value`, from an object of sap's or a caller there, as it goes to client `number`.
fn incoming(
    value: Struct<Incoming>,
    number: u64,
    stubs: &Stubs,
    events: &Arc<Queue<Event>>,
) -> Value<Arc<Held>> {
    let capabilities = value.capabilities.into_iter();
    let capabilities = capabilities.filter_map(|(word, incoming)| {
        let capability = match incoming {
            Incoming::Held(held) => Capability::Ours(held),
            // From a connection that is over, it is nothing.
            Incoming::Stub { badge, copy } => match stubs.object(badge)? {
                (owner, import) if owner == number => Capability::Theirs(import),
                // Another client's object: calls on it go through here, to that one.
                _ => Capability::Ours(Held::new(Arc::new(copy), Number::None, false, events)),
            },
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
