//! Connections by TCP (`interfaces/system/network.capnp`): takes those that other machines
//! make to one port, and carries bytes on them both ways. It never waits for the network's
//! server: calls on it are started, and what came of them is taken when the main thread
//! wakes (`sap_rpc::Asker`).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::network_capnp::network::listen_results;
use sap_interfaces::network_capnp::tcp_connection::{close_results, read_results, write_results};
use sap_interfaces::network_capnp::tcp_listener::accept_results;
use sap_interfaces::rpc::network::Client as Network;
use sap_interfaces::rpc::tcp_connection::Client as TcpConnection;
use sap_interfaces::rpc::tcp_listener::Client as TcpListener;
use sap_rpc::{Arrival, Asker, CALL_WORDS, Error, Import, MAX_OBJECTS, Question};
use sap_rt::channels::MAX_ANSWER;
use sap_rt::println;

/// The most bytes one call writes: what is left of the longest besides its own words, and the
/// params' pointer.
const MAX_WRITE: usize = (MAX_ANSWER - CALL_WORDS - 1) * size_of::<u64>();

/// The most bytes that may wait for the other end to take them. One that has more coming
/// asks and doesn't read the answers, and is cut off.
pub const MAX_UNSENT: usize = 1 << 20;

/// How many connections there may be at once. Each is an object on the channel, as are the
/// network, the listener and the next to be accepted.
const MOST: usize = MAX_OBJECTS - 4;

/// What happened.
pub enum Event {
    /// Somebody connected: the connection has this number from now on.
    Opened(u64),
    /// The next bytes on it. More are read once `Sockets::go_on` is called.
    Received(u64, Vec<u8>),
    /// It is over, and wasn't closed here.
    Ended(u64),
}

/// The port, and the connections made to it.
pub struct Sockets<'b> {
    asker: Asker<'b>,
    network: Import,
    port: u16,
    listener: Listener,
    connections: BTreeMap<u64, Socket>,
    /// Those that `send` ended, which `take` tells.
    cut_off: Vec<u64>,
    /// Objects of connections that are closed, which the server has yet to hear.
    released: Vec<Import>,
    /// Memory for a call or an answer.
    words: Vec<u64>,
}

enum Listener {
    Unasked,
    Asked(Question<listen_results::Owned>),
    /// And the call for the next connection.
    Known(Import, Option<Question<accept_results::Owned>>),
}

struct Socket {
    object: Import,
    reading: Option<Question<read_results::Owned>>,
    /// And how many of the first bytes of `unsent` it writes.
    writing: Option<(Question<write_results::Owned>, usize)>,
    unsent: VecDeque<u8>,
    state: State,
}

enum State {
    Open,
    /// To be closed once everything is written.
    Closes,
    Closing(Question<close_results::Owned>),
    /// It is closed, and answers to other calls on it may be left.
    Closed,
}

impl<'b> Sockets<'b> {
    /// Those made to `port` of this machine, by the object `network` of the server at the
    /// other end of `asker`.
    pub fn new(asker: Asker<'b>, network: Import, port: u16) -> Self {
        Sockets {
            asker,
            network,
            port,
            listener: Listener::Unasked,
            connections: BTreeMap::new(),
            cut_off: Vec::new(),
            released: Vec::new(),
            words: vec![0; MAX_ANSWER],
        }
    }

    /// Whether there is nothing to do here before the thread sleeps (`Asker::sleeps`).
    pub fn sleeps(&mut self) -> bool {
        self.asker.sleeps()
    }

    pub fn woke(&mut self, signals: u64) {
        self.asker.woke(signals);
    }

    /// Take the server's answers: what happened since the last time. New connections have
    /// numbers after `last`, which this counts on. An error means that the server is gone,
    /// or that there is no listening on the port.
    pub fn take(&mut self, last: &mut u64) -> Result<Vec<Event>, Error> {
        let cut_off = self.cut_off.drain(..);
        let mut events: Vec<Event> = cut_off.map(Event::Ended).collect();
        while let Some(arrival) = self.asker.next(&mut self.words)? {
            let mut connections = self.connections.iter_mut();
            if let Some((&number, socket)) = connections.find(|(_, socket)| socket.asked(&arrival))
            {
                socket.take(number, arrival, &mut events);
                if socket.is_over() {
                    let socket = self.connections.remove(&number);
                    self.released.extend(socket.map(|socket| socket.object));
                }
            } else if let Some(object) = self.listener.take(arrival)? {
                *last += 1;
                self.connections.insert(*last, Socket::new(object));
                events.push(Event::Opened(*last));
            }
        }
        Ok(events)
    }

    /// Send `bytes` on connection `number`, after all else. If the other end hasn't taken
    /// what was sent before, and that is too much, the connection is over.
    pub fn send(&mut self, number: u64, bytes: &[u8]) {
        let Some(socket) = self.connections.get_mut(&number) else {
            return;
        };
        if socket.unsent.len() + bytes.len() > MAX_UNSENT {
            println!("somebody who doesn't read is cut off");
            socket.give_up();
            self.cut_off.push(number);
            return;
        }
        socket.unsent.extend(bytes);
    }

    /// Close connection `number` once everything is sent. Nothing more is heard of it.
    pub fn close(&mut self, number: u64) {
        if let Some(socket) = self.connections.get_mut(&number)
            && matches!(socket.state, State::Open)
        {
            socket.state = State::Closes;
        }
    }

    /// Make all calls that there is something for, as far as the server has room for them.
    pub fn go_on(&mut self) -> Result<(), Error> {
        while let Some(object) = self.released.pop() {
            if !self.asker.release(&object)? {
                self.released.push(object);
                return Ok(());
            }
        }

        let (asker, words) = (&mut self.asker, &mut self.words);
        match &mut self.listener {
            Listener::Unasked => {
                let mut network = Network(asker.object(&self.network));
                let port = self.port;
                let asked = network.start_listen(words, |mut params, _| params.set_port(port));
                if let Some(asked) = unless_full(asked)? {
                    self.listener = Listener::Asked(asked);
                }
            }
            Listener::Asked(_) => {}
            Listener::Known(listener, accepting) => {
                if accepting.is_none() && self.connections.len() < MOST {
                    let asked = TcpListener(asker.object(listener)).start_accept(words, |_, _| ());
                    *accepting = unless_full(asked)?;
                }
            }
        }
        for socket in self.connections.values_mut() {
            socket.go_on(asker, words)?;
        }
        Ok(())
    }
}

impl Listener {
    /// Take the answer `arrival` to one of its questions: the next connection, if it is
    /// that. If there is something wrong with that, the one after it is asked for.
    fn take(&mut self, arrival: Arrival<'_>) -> Result<Option<Import>, Error> {
        match core::mem::replace(self, Listener::Unasked) {
            Listener::Asked(question) if arrival.answers(&question) => {
                let reply = arrival.results(question)?;
                let listener = reply.get()?.listener_import(&reply.capabilities());
                *self = Listener::Known(listener.ok_or(Error::Malformed)?, None);
                Ok(None)
            }
            Listener::Known(listener, Some(question)) if arrival.answers(&question) => {
                *self = Listener::Known(listener, None);
                let reply = match arrival.results(question) {
                    Err(Error::Exception(_)) => return Ok(None),
                    reply => reply?,
                };
                Ok(reply.get()?.connection_import(&reply.capabilities()))
            }
            other => {
                *self = other;
                Ok(None)
            }
        }
    }
}

impl Socket {
    fn new(object: Import) -> Self {
        Socket {
            object,
            reading: None,
            writing: None,
            unsent: VecDeque::new(),
            state: State::Open,
        }
    }

    /// Whether `arrival` is the answer to one of its questions.
    fn asked(&self, arrival: &Arrival<'_>) -> bool {
        let reading = self.reading.as_ref();
        let writing = self.writing.as_ref();
        reading.is_some_and(|question| arrival.answers(question))
            || writing.is_some_and(|(question, _)| arrival.answers(question))
            || matches!(&self.state, State::Closing(question) if arrival.answers(question))
    }

    /// Whether it is closed, and no answer is left to come.
    fn is_over(&self) -> bool {
        matches!(self.state, State::Closed) && self.reading.is_none() && self.writing.is_none()
    }

    /// Take the answer `arrival` to one of its questions, and add to `events` what that says
    /// of connection `number`.
    fn take(&mut self, number: u64, arrival: Arrival<'_>, events: &mut Vec<Event>) {
        if let Some((_, length)) = self.writing.take_if(|(asked, _)| arrival.answers(asked)) {
            // If it failed, reading does too.
            self.unsent.drain(..length.min(self.unsent.len()));
            return;
        }
        if matches!(&self.state, State::Closing(question) if arrival.answers(question)) {
            self.state = State::Closed;
            return;
        }
        let Some(question) = self.reading.take_if(|asked| arrival.answers(asked)) else {
            return;
        };

        let read = arrival.results(question).and_then(|reply| {
            let data = reply.get()?.get_data().map_err(|_| Error::Malformed)?;
            Ok(data.to_vec())
        });
        if !matches!(self.state, State::Open) {
            return;
        }
        match read {
            Ok(bytes) if !bytes.is_empty() => events.push(Event::Received(number, bytes)),
            _ => {
                self.give_up();
                events.push(Event::Ended(number));
            }
        }
    }

    /// Have it closed without sending what is left.
    fn give_up(&mut self) {
        self.unsent.clear();
        if matches!(self.state, State::Open) {
            self.state = State::Closes;
        }
    }

    /// Make the calls that there is something for, as far as there is room for them.
    fn go_on(&mut self, asker: &mut Asker<'_>, words: &mut [u64]) -> Result<(), Error> {
        let mut client = TcpConnection(asker.object(&self.object));
        if self.writing.is_none() && !self.unsent.is_empty() {
            let bytes = &self.unsent.make_contiguous()[..];
            let bytes = &bytes[..bytes.len().min(MAX_WRITE)];
            let asked = client.start_write(words, |mut params, _| params.set_data(bytes));
            self.writing = unless_full(asked)?.map(|question| (question, bytes.len()));
        }
        match self.state {
            State::Open if self.reading.is_none() => {
                self.reading = unless_full(client.start_read(words, |_, _| ()))?;
            }
            State::Closes if self.writing.is_none() && self.unsent.is_empty() => {
                if let Some(question) = unless_full(client.start_close(words, |_, _| ()))? {
                    self.state = State::Closing(question);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// None if the server had no room for a call, which is made again when it has.
pub fn unless_full<Q>(asked: Result<Q, Error>) -> Result<Option<Q>, Error> {
    match asked {
        Ok(question) => Ok(Some(question)),
        Err(Error::NoRoom) => Ok(None),
        Err(error) => Err(error),
    }
}
