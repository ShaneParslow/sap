//! What clients have connected or listen on, and their calls on it that wait
//! (`TcpConnection` and `TcpListener` in `interfaces/system/network.capnp`).
//!
//! Each connection has a socket of `smoltcp`'s, and a listener has one for the next to
//! connect, and one for each that did and wasn't accepted yet. A call is noted here, and
//! `Tcp::progress` answers those that it can, whenever something happened.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use sap_rpc::{Exception, Kind, Waiting};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::Socket as AnySocket;
use smoltcp::socket::tcp::{RecvError, Socket, SocketBuffer, State};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{IpAddress, IpEndpoint};

use crate::answers::{Ready, Results};
use crate::stack::Stack;

/// How much a connection keeps that was received and not read, or written and not yet
/// received at the other end.
const BUFFER: usize = 32 << 10;
/// Memory that is left alone when somebody wants a connection, for all else.
const SPARE: usize = 128 << 10;

/// How many may have connected to a port and wait to be accepted. Nobody asked for the memory
/// they take but whoever connects, who may be anybody.
const BACKLOG: usize = 16;

/// How long the other end may leave something unanswered.
const SILENCE: Duration = Duration::from_secs(60);
/// How long connecting may take.
const CONNECTING: Duration = Duration::from_secs(30);
/// How long after `close` the other end may take to read the rest, and to close too.
const CLOSING: Duration = Duration::from_secs(60);
/// How long there is then to tell it that the connection is broken.
const BREAKING: Duration = Duration::from_secs(5);

/// The ports for a connection's own end.
const OWN_PORTS: core::ops::RangeInclusive<u16> = 49152..=65535;

/// A connection that somebody has, or waits for.
struct Connection {
    /// Whose it is: the client that asked for it, by its channel.
    owner: u64,
    socket: SocketHandle,
    /// The call to connect, which waits until there is a connection, and until when. It has
    /// yet to begin while there is an endpoint: until the machine has an address.
    connecting: Option<(Waiting, Instant, Option<IpEndpoint>)>,
    /// The call to read, and how much it has room for.
    reading: Option<(Waiting, usize)>,
    /// The call to write, what, and how much of that is taken.
    writing: Option<(Waiting, Vec<u8>, usize)>,
}

struct Listener {
    owner: u64,
    port: u16,
    /// The socket for the next to connect; none while `connected` is full.
    next: Option<SocketHandle>,
    /// Those that began to, in order.
    connected: VecDeque<SocketHandle>,
    accepting: Option<Waiting>,
}

/// All of them, by their numbers, which are never used again.
#[derive(Default)]
pub struct Tcp {
    connections: BTreeMap<u64, Connection>,
    listeners: BTreeMap<u64, Listener>,
    /// The last number.
    last: u64,
    /// The sockets that nobody has any more, and when they are to be done.
    closing: Vec<(SocketHandle, Instant)>,
}

/// A socket with room for `BUFFER` bytes each way.
fn new_socket() -> Result<Socket<'static>, Exception> {
    let full = |_| Exception::new(Kind::Overloaded, "no memory for another connection");
    let buffer = || {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(BUFFER).map_err(full)?;
        bytes.resize(BUFFER, 0u8);
        Ok::<_, Exception>(SocketBuffer::new(bytes))
    };
    let (received, sent) = (buffer()?, buffer()?);
    Vec::<u8>::new().try_reserve_exact(SPARE).map_err(full)?;

    let mut socket = Socket::new(received, sent);
    socket.set_timeout(Some(SILENCE));
    // What is written is sent at once.
    socket.set_nagle_enabled(false);
    Ok(socket)
}

/// Whether the other end answered, so that the connection is one, or was.
fn is_made(state: State) -> bool {
    !matches!(state, State::Listen | State::SynSent | State::SynReceived)
}

/// Why a call on something that is gone, or that somebody closed, fails.
fn closed() -> Exception {
    Exception::failed("it is closed")
}

fn broken() -> Exception {
    Exception::new(Kind::Disconnected, "the connection is broken")
}

fn busy() -> Exception {
    Exception::failed("another call waits for that already")
}

impl Tcp {
    fn new_number(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// Connect to `to`, for the client `owner`, whose call is `waiting`.
    pub fn connect(
        &mut self,
        stack: &mut Stack,
        owner: u64,
        to: IpEndpoint,
        now: Instant,
        wait: impl FnOnce() -> Waiting,
    ) -> Result<(), Exception> {
        let socket = new_socket().or_else(|_| {
            self.forget_ended(stack);
            new_socket()
        });
        let socket = stack.sockets.add(socket?);
        let number = self.new_number();
        self.connections.insert(
            number,
            Connection {
                owner,
                socket,
                connecting: Some((wait(), now + CONNECTING, Some(to))),
                reading: None,
                writing: None,
            },
        );
        Ok(())
    }

    /// Listen on `port` for the client `owner`: the listener's number.
    pub fn listen(&mut self, stack: &mut Stack, owner: u64, port: u16) -> Result<u64, Exception> {
        if port == 0 {
            return Err(Exception::failed("there is no port 0"));
        }
        if self.listeners.values().any(|other| other.port == port) {
            return Err(Exception::failed("somebody listens on this port already"));
        }
        let next = listen_on(stack, port)?;
        let number = self.new_number();
        self.listeners.insert(
            number,
            Listener {
                owner,
                port,
                next: Some(next),
                connected: VecDeque::new(),
                accepting: None,
            },
        );
        Ok(number)
    }

    /// Note a call to read from connection `number`, with room for `most` bytes.
    pub fn read(
        &mut self,
        number: u64,
        most: usize,
        wait: impl FnOnce() -> Waiting,
    ) -> Result<(), Exception> {
        let connection = self.connections.get_mut(&number).ok_or_else(closed)?;
        if connection.reading.is_some() {
            return Err(busy());
        }
        connection.reading = Some((wait(), most));
        Ok(())
    }

    /// Note a call to write `data` to connection `number`.
    pub fn write(
        &mut self,
        number: u64,
        data: &[u8],
        wait: impl FnOnce() -> Waiting,
    ) -> Result<(), Exception> {
        let connection = self.connections.get_mut(&number).ok_or_else(closed)?;
        if connection.writing.is_some() {
            return Err(busy());
        }
        connection.writing = Some((wait(), data.to_vec(), 0));
        Ok(())
    }

    /// No more is written to connection `number`.
    pub fn end_writes(&mut self, stack: &mut Stack, number: u64) -> Result<(), Exception> {
        let connection = self.connections.get(&number).ok_or_else(closed)?;
        if connection.writing.is_some() {
            return Err(busy());
        }
        let socket = stack.sockets.get_mut::<Socket>(connection.socket);
        socket.close();
        Ok(())
    }

    /// Note a call for the next connection of listener `number`.
    pub fn accept(&mut self, number: u64, wait: impl FnOnce() -> Waiting) -> Result<(), Exception> {
        let listener = self.listeners.get_mut(&number).ok_or_else(closed)?;
        if listener.accepting.is_some() {
            return Err(busy());
        }
        listener.accepting = Some(wait());
        Ok(())
    }

    /// Close connection `number`. The calls that wait for it fail.
    pub fn close_connection(
        &mut self,
        stack: &mut Stack,
        number: u64,
        now: Instant,
        ready: &mut Ready,
    ) -> Result<(), Exception> {
        let connection = self.connections.remove(&number).ok_or_else(closed)?;
        let connecting = connection.connecting.map(|(waiting, ..)| waiting);
        let reading = connection.reading.map(|(waiting, _)| waiting);
        let writing = connection.writing.map(|(waiting, ..)| waiting);
        for waiting in [connecting, reading, writing].into_iter().flatten() {
            ready.add(waiting, Results::Failed(closed()));
        }
        self.leave(stack, connection.socket, now);
        Ok(())
    }

    /// Close listener `number`. The call that waits for it fails.
    pub fn close_listener(
        &mut self,
        stack: &mut Stack,
        number: u64,
        now: Instant,
        ready: &mut Ready,
    ) -> Result<(), Exception> {
        let listener = self.listeners.remove(&number).ok_or_else(closed)?;
        if let Some(waiting) = listener.accepting {
            ready.add(waiting, Results::Failed(closed()));
        }
        if let Some(next) = listener.next {
            stack.sockets.remove(next);
        }
        for socket in listener.connected {
            // They were never heard, and hear that at once.
            stack.sockets.get_mut::<Socket>(socket).abort();
            self.closing.push((socket, now + BREAKING));
        }
        Ok(())
    }

    /// Nobody has `socket` any more: what was written is still sent.
    fn leave(&mut self, stack: &mut Stack, socket: SocketHandle, now: Instant) {
        stack.sockets.get_mut::<Socket>(socket).close();
        self.closing.push((socket, now + CLOSING));
    }

    /// Remove the sockets of connections that both ends closed. They stay for some seconds
    /// otherwise, to tell the other end once more if it didn't hear that this one did.
    fn forget_ended(&mut self, stack: &mut Stack) {
        self.closing.retain(|&(socket, _)| {
            let is_ended = stack.sockets.get::<Socket>(socket).state() == State::TimeWait;
            if is_ended {
                stack.sockets.remove(socket);
            }
            !is_ended
        });
    }

    /// Client `owner` is gone, and with it all it has, and its calls.
    pub fn client_ended(&mut self, stack: &mut Stack, owner: u64, now: Instant, ready: &mut Ready) {
        let waits = |waiting: &Waiting| waiting.client() == Some(owner);
        for connection in self.connections.values_mut() {
            connection.reading.take_if(|(waiting, _)| waits(waiting));
            connection.writing.take_if(|(waiting, ..)| waits(waiting));
        }
        for listener in self.listeners.values_mut() {
            listener.accepting.take_if(|waiting| waits(waiting));
        }

        // Calls of others on it fail.
        let connections = self.connections.iter();
        let own = connections.filter(|(_, connection)| connection.owner == owner);
        for number in own.map(|(&number, _)| number).collect::<Vec<_>>() {
            let _ = self.close_connection(stack, number, now, ready);
        }
        let listeners = self.listeners.iter();
        let own = listeners.filter(|(_, listener)| listener.owner == owner);
        for number in own.map(|(&number, _)| number).collect::<Vec<_>>() {
            let _ = self.close_listener(stack, number, now, ready);
        }
    }

    /// A frame arrived: if somebody connected with it, have a socket for the next.
    pub fn frame_taken(&mut self, stack: &mut Stack) {
        for listener in self.listeners.values_mut() {
            listener.look(stack);
        }
    }

    /// Answer the calls that can be, and be done with the sockets that are.
    pub fn progress(&mut self, stack: &mut Stack, now: Instant, ready: &mut Ready) {
        let mut failed = Vec::new();
        let ports: Vec<u16> = self.own_ports(stack);
        for (&number, connection) in &mut self.connections {
            if !connection.progress(stack, number, now, &ports, ready) {
                failed.push(number);
            }
        }
        for number in failed {
            let _ = self.close_connection(stack, number, now, ready);
        }

        let mut accepted = Vec::new();
        for listener in self.listeners.values_mut() {
            listener.look(stack);
            if let Some(socket) = listener.first_made(stack)
                && let Some(waiting) = listener.accepting.take()
            {
                // The connection belongs to who accepts it, on a channel as whoever listens.
                let owner = waiting.client().unwrap_or(listener.owner);
                accepted.push((owner, socket, waiting));
            }
        }
        for (owner, socket, waiting) in accepted {
            let number = self.new_number();
            let from = stack.sockets.get::<Socket>(socket).remote_endpoint();
            self.connections.insert(
                number,
                Connection {
                    owner,
                    socket,
                    connecting: None,
                    reading: None,
                    writing: None,
                },
            );
            ready.add(waiting, Results::Accepted(number, from));
        }

        self.closing
            .retain_mut(|(socket, until)| !is_done(stack, *socket, until, now));
    }

    /// The ports at this end that are in use.
    fn own_ports(&self, stack: &Stack) -> Vec<u16> {
        let sockets = stack.sockets.iter().filter_map(|(_, socket)| match socket {
            AnySocket::Tcp(socket) => socket.local_endpoint(),
            _ => None,
        });
        sockets.map(|endpoint| endpoint.port).collect()
    }

    /// When something here is next to happen by itself, if `smoltcp` doesn't know of it.
    pub fn next(&self) -> Option<Instant> {
        let connecting = self.connections.values();
        let connecting = connecting.filter_map(|connection| connection.connecting.as_ref());
        let connecting = connecting.map(|&(_, until, _)| until);
        let closing = self.closing.iter().map(|&(_, until)| until);
        connecting.chain(closing).min()
    }
}

impl Connection {
    /// Answer the calls that can be. Returns whether there is a connection, or may be yet.
    fn progress(
        &mut self,
        stack: &mut Stack,
        number: u64,
        now: Instant,
        ports: &[u16],
        ready: &mut Ready,
    ) -> bool {
        if let Some((waiting, until, to)) = self.connecting.take() {
            let to = match to {
                Some(to) if stack.is_configured() => {
                    if !begin(stack, self.socket, to, ports) {
                        let reason = "there is no way to this address";
                        ready.add(waiting, Results::Failed(Exception::failed(reason)));
                        return false;
                    }
                    None
                }
                to => to,
            };
            let state = stack.sockets.get::<Socket>(self.socket).state();
            if to.is_some() || !is_made(state) {
                if now < until {
                    self.connecting = Some((waiting, until, to));
                    return true;
                }
                let reason = "nobody answers at this address";
                ready.add(waiting, Results::Failed(Exception::failed(reason)));
                return false;
            }
            if state == State::Closed {
                let reason = "the other machine refuses, or doesn't answer";
                ready.add(waiting, Results::Failed(Exception::failed(reason)));
                return false;
            }
            ready.add(waiting, Results::Connected(number));
        }

        let socket = stack.sockets.get_mut::<Socket>(self.socket);
        if let Some((waiting, most)) = self.reading.take() {
            match read(socket, most) {
                Some(results) => ready.add(waiting, results),
                None => self.reading = Some((waiting, most)),
            }
        }
        if let Some((waiting, data, taken)) = self.writing.take() {
            match socket.send_slice(&data[taken..]) {
                Err(_) => ready.add(waiting, Results::Failed(broken())),
                Ok(more) if taken + more == data.len() => ready.add(waiting, Results::Written),
                Ok(more) => self.writing = Some((waiting, data, taken + more)),
            }
        }
        true
    }
}

/// Have `socket` connect to `to`, from a port that isn't one of `ports`: whether it could
/// begin to.
fn begin(stack: &mut Stack, socket: SocketHandle, to: IpEndpoint, ports: &[u16]) -> bool {
    // From any on: whoever wants to interfere with a connection has to guess it.
    let count = OWN_PORTS.len();
    let first = usize::from(u16::from_le_bytes(stack.random.next())) % count;
    let all = OWN_PORTS.skip(first).chain(OWN_PORTS).take(count);
    let Some(own) = all.into_iter().find(|port| !ports.contains(port)) else {
        return false;
    };
    let socket = stack.sockets.get_mut::<Socket>(socket);
    socket.connect(stack.interface.context(), to, own).is_ok()
}

/// Up to `most` of the bytes that `socket` received. None if there may be some later.
fn read(socket: &mut Socket<'_>, most: usize) -> Option<Results> {
    let mut data = alloc::vec![0; socket.recv_queue().min(most)];
    match socket.recv_slice(&mut data) {
        Ok(0) => None,
        Ok(length) => {
            data.truncate(length);
            Some(Results::Read(data))
        }
        Err(RecvError::Finished) => Some(Results::Read(Vec::new())),
        Err(RecvError::InvalidState) => Some(Results::Failed(broken())),
    }
}

/// A socket that waits for somebody to connect to `port`.
fn listen_on(stack: &mut Stack, port: u16) -> Result<SocketHandle, Exception> {
    let mut socket = new_socket()?;
    let listens = socket.listen(port);
    listens.map_err(|_| Exception::failed("couldn't listen on this port"))?;
    Ok(stack.sockets.add(socket))
}

impl Listener {
    /// See whether somebody connected, and who of them gave up.
    fn look(&mut self, stack: &mut Stack) {
        let state = |stack: &Stack, socket| stack.sockets.get::<Socket>(socket).state();
        if let Some(next) = self.next
            && state(stack, next) != State::Listen
        {
            self.connected.push_back(next);
            self.next = None;
        }
        self.connected.retain(|&socket| {
            // One that listens again was told that it isn't wanted before there was a
            // connection.
            let is_there = !matches!(state(stack, socket), State::Closed | State::Listen);
            if !is_there {
                stack.sockets.remove(socket);
            }
            is_there
        });
        if self.next.is_none() && self.connected.len() < BACKLOG {
            // Without memory for it now, there may be some the next time.
            self.next = listen_on(stack, self.port).ok();
        }
    }

    /// Take the first connection that is made, if somebody waits for one.
    fn first_made(&mut self, stack: &Stack) -> Option<SocketHandle> {
        self.accepting.as_ref()?;
        let mut connected = self.connected.iter();
        let made = |&socket: &SocketHandle| is_made(stack.sockets.get::<Socket>(socket).state());
        let place = connected.position(made)?;
        self.connected.remove(place)
    }
}

/// Whether `socket`, which nobody has any more, could be removed. Once it is `until`, the
/// other end hears that the connection is broken.
fn is_done(stack: &mut Stack, socket: SocketHandle, until: &mut Instant, now: Instant) -> bool {
    let state = stack.sockets.get_mut::<Socket>(socket);
    // While it has another end, that has yet to hear something.
    let mut is_done = state.state() == State::Closed && state.remote_endpoint().is_none();
    if !is_done && *until <= now {
        // It has been told so already, or nothing can be sent to it.
        is_done = state.state() == State::Closed;
        state.abort();
        *until = now + BREAKING;
    }
    if is_done {
        stack.sockets.remove(socket);
    }
    is_done
}

/// The address that `bytes` are.
pub fn address(bytes: &[u8]) -> Result<IpAddress, Exception> {
    let bytes: [u8; 4] = bytes
        .try_into()
        .map_err(|_| Exception::failed("not an IPv4 address: 4 bytes"))?;
    Ok(IpAddress::Ipv4(bytes.into()))
}
