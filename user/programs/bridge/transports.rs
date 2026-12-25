//! The ways other machines have to this one, up to who they are: the serial line, which has
//! one connection at a time (`sap_line`), and TCP, which has any number (`sockets`). On each
//! connection there is an encrypted one (`sap_secure`), whose other end first shows who it
//! is, and isn't heard before it is let in (`identity`). What is said then is for `bridge`.
//!
//! Every connection has a number that no other ever has, so nothing that is meant for one
//! goes to the next.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use sap_line::{Decoder, Frame, Session};
use sap_rt::println;
use sap_rt::sys::time;
use sap_secure::{PublicKey, Secure};

use crate::identity::Identity;
use crate::port::Port;
use crate::sockets::{self, Sockets};

/// How long somebody may take to show who they are, in seconds, and how many may be about to
/// at once: the first of more is cut off.
const LONGEST: u64 = 10;
const MOST: usize = 16;

/// What `bridge` hears of the connections, by their numbers.
pub enum Heard {
    /// Somebody who is let in.
    Client(u64),
    /// What they say next.
    Content(u64, Vec<u8>),
    /// They are gone, and nothing can be said to them any more.
    Gone(u64),
}

/// The connections, and what they come from.
pub struct Transports<'b> {
    identity: Identity,
    /// The serial port, if the machine has one, and the frames that come from it.
    port: Option<Port<'b>>,
    decoder: Decoder,
    /// The connection that has the line.
    on_line: Option<u64>,
    /// The last one that was told goodbye there, by its number on the line. What still
    /// comes of it isn't answered: it may hang up at any time, and QEMU's port is stuck if
    /// something is written then (`virtio-serial/port.rs`).
    told: Option<u64>,
    sockets: Option<Sockets<'b>>,
    connections: BTreeMap<u64, Connection>,
    /// The last number.
    last: u64,
    /// Ticks per second of the clock.
    second: u64,
}

struct Connection {
    transport: Transport,
    secure: Secure,
    /// Until when the other end may show who it is, if it hasn't.
    arriving: Option<u64>,
}

enum Transport {
    Line(Session),
    /// `sockets` has it, by the same number.
    Tcp,
}

impl<'b> Transports<'b> {
    /// Those by the serial port `port` and by `sockets`, as far as there are these. Whoever
    /// was connected by the port before is told that this is over.
    pub fn new(
        identity: Identity,
        port: Option<Port<'b>>,
        sockets: Option<Sockets<'b>>,
        second: u64,
    ) -> Self {
        let mut transports = Transports {
            identity,
            port,
            decoder: Decoder::new(),
            on_line: None,
            told: None,
            sockets,
            connections: BTreeMap::new(),
            last: 0,
            second,
        };
        transports.write(&sap_line::begin());
        transports
    }

    /// Whether there is nothing to do here before the thread sleeps.
    pub fn sleeps(&mut self) -> bool {
        // Both have to be asked, as each prepares to be woken.
        let port_sleeps = self.port.as_mut().is_none_or(Port::sleeps);
        let sockets_sleep = self.sockets.as_mut().is_none_or(Sockets::sleeps);
        port_sleeps && sockets_sleep
    }

    pub fn woke(&mut self, signals: u64) {
        if let Some(port) = &mut self.port {
            port.woke(signals);
        }
        if let Some(sockets) = &mut self.sockets {
            sockets.woke(signals);
        }
    }

    /// Take what came from the serial port. The next is asked for by `go_on`.
    ///
    /// Panics if the port's driver is gone, so that this program is started again, and finds
    /// the next one.
    pub fn take_from_line(&mut self) -> Vec<Heard> {
        let mut heard = Vec::new();
        let Some(port) = &mut self.port else {
            return heard;
        };
        let bytes = port.take().expect("bridge: the serial port");
        if port.has_lost()
            && let Some(last) = self.on_line
        {
            self.cut_off(last, &mut heard);
        }
        for frame in self.decoder.take(&bytes) {
            self.take_frame(frame, &mut heard);
        }
        heard
    }

    /// Take what came by TCP. The next is asked for by `go_on`.
    ///
    /// Panics if the network's server is gone, so that this program is started again, with
    /// that.
    pub fn take_from_sockets(&mut self) -> Vec<Heard> {
        let mut heard = Vec::new();
        let Some(sockets) = &mut self.sockets else {
            return heard;
        };
        let events = sockets.take(&mut self.last);
        for event in events.expect("bridge: the network") {
            match event {
                sockets::Event::Opened(number) => {
                    self.make_room();
                    self.add(number, Transport::Tcp);
                }
                sockets::Event::Received(number, bytes) => self.take(number, &bytes, &mut heard),
                sockets::Event::Ended(number) => self.cut_off(number, &mut heard),
            }
        }
        heard
    }

    /// Ask for what comes next, and have sent what there is to send.
    pub fn go_on(&mut self) {
        if let Some(port) = &mut self.port {
            port.go_on().expect("bridge: the serial port");
        }
        if let Some(sockets) = &mut self.sockets {
            sockets.go_on().expect("bridge: the network");
        }
    }

    /// Say `content` to the other end of connection `number`, if it is there.
    pub fn send(&mut self, number: u64, content: &[u8]) {
        if let Some(connection) = self.connections.get_mut(&number) {
            connection.secure.send(content);
            self.send_output(number);
        }
    }

    /// Say `content`, if that is something, to the other end of connection `number`, and end
    /// it once everything is sent.
    pub fn end(&mut self, number: u64, content: &[u8]) {
        let Some(mut connection) = self.connections.remove(&number) else {
            return;
        };
        if !content.is_empty() {
            connection.secure.send(content);
        }
        let output = connection.secure.take_output();
        match connection.transport {
            Transport::Line(mut session) => {
                self.on_line = None;
                self.told = Some(session.connection());
                // In one piece: the other end may hang up once it has read `content`.
                let mut frames = session.send(&output);
                frames.extend(session.end());
                self.write(&frames);
            }
            Transport::Tcp => {
                if let Some(sockets) = &mut self.sockets {
                    sockets.send(number, &output);
                    sockets.close(number);
                }
            }
        }
    }

    /// Cut off those who don't say who they are.
    pub fn end_silent(&mut self) {
        let now = time();
        let silent = self.connections.iter();
        let silent = silent.filter(|(_, other)| other.arriving.is_some_and(|until| until <= now));
        for number in silent.map(|(&number, _)| number).collect::<Vec<_>>() {
            self.end(number, &[]);
        }
    }

    /// Whether somebody has yet to say who they are.
    pub fn is_somebody_arriving(&self) -> bool {
        self.connections
            .values()
            .any(|connection| connection.arriving.is_some())
    }

    /// Before one more arrives.
    fn make_room(&mut self) {
        let arriving = self.connections.iter();
        let arriving = arriving.filter(|(_, connection)| connection.arriving.is_some());
        let mut arriving = arriving.map(|(&number, _)| number);
        let first = arriving.next();
        if let Some(first) = first
            && arriving.count() + 1 >= MOST
        {
            self.end(first, &[]);
        }
    }

    /// The new connection `number`.
    fn add(&mut self, number: u64, transport: Transport) {
        let connection = Connection {
            transport,
            secure: self.identity.accept(),
            arriving: Some(time() + LONGEST * self.second),
        };
        self.connections.insert(number, connection);
    }

    /// End connection `number`, which has been heard of if it was let in.
    fn cut_off(&mut self, number: u64, heard: &mut Vec<Heard>) {
        let connection = self.connections.get(&number);
        if connection.is_some_and(|connection| connection.arriving.is_none()) {
            heard.push(Heard::Gone(number));
        }
        self.end(number, &[]);
    }

    /// Take `frame`, the next from the line.
    fn take_frame(&mut self, frame: Frame, heard: &mut Vec<Heard>) {
        // Who opens a connection has the line now, whatever became of the last one.
        // TODO: have the port tell when the line is closed: whoever goes without a goodbye
        // has their capabilities held here until the next one comes.
        let is_known = self.session().is_some_and(|session| session.has(&frame));
        if !is_known {
            if self.told == Some(frame.connection) {
                return;
            }
            let Some(session) = Session::accept(&frame) else {
                return self.write(&Session::refuse(&frame));
            };
            if let Some(last) = self.on_line {
                self.cut_off(last, heard);
            }
            self.last += 1;
            self.on_line = Some(self.last);
            self.add(self.last, Transport::Line(session));
        }

        let received = self.session().map(|session| session.receive(frame));
        let (Some(number), Some(received)) = (self.on_line, received) else {
            return;
        };
        match received {
            Ok(bytes) => self.take(number, &bytes, heard),
            Err(error) => {
                if error == sap_line::Error::Lost {
                    println!("something was lost on the line");
                }
                self.cut_off(number, heard);
            }
        }
    }

    /// The connection that has the line, as `sap_line` knows it.
    fn session(&mut self) -> Option<&mut Session> {
        let connection = self.connections.get_mut(&self.on_line?)?;
        match &mut connection.transport {
            Transport::Line(session) => Some(session),
            Transport::Tcp => None,
        }
    }

    /// Take `bytes`, the next on connection `number`.
    fn take(&mut self, number: u64, bytes: &[u8], heard: &mut Vec<Heard>) {
        let Some(connection) = self.connections.get_mut(&number) else {
            return;
        };
        let content = match connection.secure.receive(bytes) {
            Ok(content) => content,
            Err(error) => {
                println!("the other end is cut off: {error:?}");
                return self.cut_off(number, heard);
            }
        };

        if connection.arriving.is_some() {
            let other = connection.secure.other();
            // The next of the handshake.
            self.send_output(number);
            let Some(other) = other else {
                return;
            };
            if !self.let_in(number, other) {
                return;
            }
            heard.push(Heard::Client(number));
        }
        if !content.is_empty() {
            heard.push(Heard::Content(number, content));
        }
    }

    /// Whether whoever is at the other end of connection `number`, with the key `other`, is
    /// let in. If not, they are told so, and the connection ends.
    fn let_in(&mut self, number: u64, other: PublicKey) -> bool {
        let Some(connection) = self.connections.get_mut(&number) else {
            return false;
        };
        // Anybody may be the first to come by TCP.
        let may_own = matches!(connection.transport, Transport::Line(_));
        if self.identity.admits(other, may_own) {
            connection.arriving = None;
            return true;
        }
        println!("somebody with the key {other} isn't let in");
        self.end(number, &sap_remote::refusal("this machine isn't for you"));
        false
    }

    /// Send what the encrypted connection of `number` has to send.
    fn send_output(&mut self, number: u64) {
        let Some(connection) = self.connections.get_mut(&number) else {
            return;
        };
        let output = connection.secure.take_output();
        if output.is_empty() {
            // On the line, a frame with nothing in it would be a goodbye.
            return;
        }
        match &mut connection.transport {
            Transport::Line(session) => {
                let frames = session.send(&output);
                self.write(&frames);
            }
            Transport::Tcp => {
                if let Some(sockets) = &mut self.sockets {
                    sockets.send(number, &output);
                }
            }
        }
    }

    /// Write `bytes`, whole frames, to the serial port.
    fn write(&mut self, bytes: &[u8]) {
        if let Some(port) = &mut self.port {
            port.send(bytes);
        }
    }
}
