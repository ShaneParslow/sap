//! The server's side: an endpoint whose badged capabilities are its objects,
//! and the channels of the clients that have one. The server waits for all of
//! them at once, in one receive on the endpoint, to which signals of the
//! channels come too, through the notification bound to its thread.
//!
//! Calls are served one at a time, each client's in the order it made them.
//! A client can't hold the server up: while there is no room for an answer
//! in a client's ring, the client's calls stay where they are.
//!
//! A server may also answer a call later (`Request::postpone`), and take messages on
//! its endpoint that aren't calls, such as the kernel's about faults
//! (`Serve::message`).
//!
//! A server with something to do at some time has a timer signal the same
//! notification, with `signal::TIMER`, and hears of it between calls (`Serve`).

use sap_channel::{Channel, Received, signal};
use sap_process::parent;
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::abi::syscall::recv_source;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;
use sap_sys::sys::Error;

use crate::Exception;
use crate::capabilities::{Arrived, Gives, Host, Window};
use crate::connection::KIND;
use crate::direct::{TARGET, as_kernel_words, label};
use crate::message::{Answer, Answered, RETURN_WORDS, Request, as_bytes, as_words, released};
use crate::objects::{Hosting, INTERFACE, Objects};

/// A server's endpoint, and what serving it takes.
#[derive(Clone, Copy, Debug)]
pub struct Listener {
    /// The capability to receive on.
    pub endpoint: usize,
    /// A reply object.
    pub reply: usize,
    /// The process's root CNode, where the capabilities given in answers are.
    pub space: usize,
    /// The first of `MAX_CAPABILITIES` empty slots there, to make the
    /// capabilities in that answers give to the server's own objects
    /// (`Sent::object`); 0 for a server that gives none.
    pub outgoing: usize,
    /// Where the capabilities in params arrive. What `serve` leaves there is
    /// deleted once the call is answered.
    pub window: Window,
}

/// The channel of one client.
pub struct ClientChannel<'b> {
    /// The badge of the capability the client calls the server with, on this
    /// channel.
    pub badge: usize,
    pub channel: Channel<'b>,
    /// The badge of the object the channel was made for, if it was made for
    /// one, and the others that the client uses.
    pub object: Option<usize>,
    pub objects: Objects<'b>,
    /// The bit of the server's notification that says that the client is
    /// gone. Its doorbell may be any other: the server looks at every channel
    /// when it wakes.
    pub hang_up: usize,
}

/// Where a server's channels come from and go to.
pub trait Channels<'b> {
    /// The channel that the client with `badge` says it opened, if there is
    /// one and it can be taken. The notification it signals is bound to the
    /// listening thread.
    fn accept(&mut self, badge: usize) -> Option<ClientChannel<'b>>;

    /// A channel whose client is gone, or broke its rules.
    fn ended(&mut self, client: ClientChannel<'b>);
}

/// For a server whose clients open none.
pub struct NoChannels;

impl Channels<'_> for NoChannels {
    fn accept(&mut self, _: usize) -> Option<ClientChannel<'static>> {
        None
    }

    fn ended(&mut self, _: ClientChannel<'_>) {}
}

/// What a server does between receives.
pub trait Serve {
    /// Answer a call.
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered;

    /// The server's timer signalled. It may have done so for a deadline that was
    /// replaced since.
    fn timer(&mut self);

    /// Take a message that arrived through the kernel, if it isn't meant as a call:
    /// whether that is so. The server replies to it itself, on the reply object in
    /// slot `reply`, or not at all. The capabilities that came with it are in the
    /// listener's window, and what is left there is deleted.
    fn message(&mut self, _message: &Message<'_>, _reply: usize) -> bool {
        false
    }

    /// A reply object for the calls to come, after an answer was postponed
    /// (`Request::postpone`), which keeps the last one.
    fn next_reply(&mut self) -> usize {
        unreachable!("a server that postpones answers has more reply objects")
    }
}

/// A message received on the endpoint, as the kernel delivers it.
pub struct Message<'m> {
    /// The badge of the capability it was sent with.
    pub badge: usize,
    pub label: usize,
    pub words: &'m [usize],
    /// How many capabilities came with it.
    pub capabilities: usize,
}

/// For a server without a timer: what answers its calls.
struct Calls<F>(F);

impl<F: FnMut(&Request<'_>, Answer<'_>) -> Answered> Serve for Calls<F> {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        (self.0)(request, answer)
    }

    fn timer(&mut self) {}
}

/// What a client's channel had to offer.
#[derive(PartialEq, Eq)]
enum Served {
    /// A call, now answered.
    Call,
    /// No call, or no room to answer one.
    Nothing,
    /// The client is gone, or broke the channel's rules.
    Ended,
}

impl Listener {
    /// Answer every call with what `serve` makes of it, until receiving
    /// fails, and say why it did. Each answer is written into `answer`: at
    /// least `MAX_MESSAGE_LENGTH` words, and at most half of what a client's
    /// ring holds.
    ///
    /// `clients` has a place for each channel. `channels` provides those that
    /// clients open, while there is a place, and takes back those that end.
    /// The notification that any there from the start signal has to be bound
    /// to this thread.
    pub fn run<'b>(
        &self,
        clients: &mut [Option<ClientChannel<'b>>],
        channels: &mut impl Channels<'b>,
        answer: &mut [u64],
        serve: impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Error {
        self.run_timed(clients, channels, answer, &mut Calls(serve))
    }

    /// The same for a server with a timer: `serve` also hears when that signals.
    /// It has to signal the notification bound to this thread.
    pub fn run_timed<'b>(
        &self,
        clients: &mut [Option<ClientChannel<'b>>],
        channels: &mut impl Channels<'b>,
        answer: &mut [u64],
        serve: &mut impl Serve,
    ) -> Error {
        assert!(answer.len() >= MAX_MESSAGE_LENGTH);
        let answer = &mut Memory {
            words: answer,
            gives: Gives::new(),
        };
        let mut words = [0u64; MAX_MESSAGE_LENGTH];
        let first = SlotRef::new(self.window.space, self.window.first);
        endpoint::set_receive_window(first, self.window.count);

        // The answer to the last call, to send with the next receive.
        let mut waiting: Option<ToReply> = None;
        let mut reply_object = self.reply;
        loop {
            let len = answer.size();
            let is_idle = clients.iter_mut().flatten().fold(true, |idle, client| {
                client.channel.prepare_to_sleep(len) && idle
            });
            let received = match (is_idle, waiting.take()) {
                (true, Some(reply)) => {
                    self.reply_and_receive(reply, reply_object, answer, &mut words)
                }
                (true, None) => {
                    endpoint::recv(self.endpoint, reply_object, as_kernel_words(&mut words))
                }
                (false, reply) => {
                    if let Some(reply) = reply {
                        self.reply(reply, reply_object, answer);
                    }
                    for client in clients.iter_mut() {
                        self.serve_channel(client, channels, answer, serve);
                    }
                    endpoint::nb_recv(self.endpoint, reply_object, as_kernel_words(&mut words))
                }
            };
            for client in clients.iter_mut().flatten() {
                client.channel.woke();
            }

            let message = match received {
                Ok(message) => message,
                Err(error) => return error,
            };
            match message.source {
                recv_source::MESSAGE => {
                    let arrived = Arrived::new(self.window, message.info.extra_caps());
                    let received = Message {
                        badge: message.badge,
                        label: message.info.label(),
                        words: &as_kernel_words(&mut words)[..message.info.length()],
                        capabilities: arrived.received().len(),
                    };
                    if serve.message(&received, reply_object) {
                        continue;
                    }

                    let call = Call {
                        badge: message.badge,
                        label: message.info.label(),
                        words: &words[..message.info.length()],
                        arrived,
                        reply: reply_object,
                    };
                    waiting = self.serve_call(call, clients, channels, answer, serve);
                    if waiting.is_none() {
                        reply_object = serve.next_reply();
                    }
                }
                recv_source::NOTIFICATION => {
                    for client in clients.iter_mut().flatten() {
                        if message.badge & client.hang_up != 0 {
                            client.channel.hang_up();
                        }
                    }
                    if message.badge & signal::TIMER != 0 {
                        serve.timer();
                    }
                }
                _ => {}
            }
        }
    }

    /// Serve the next call in a client's ring, if there is room to answer it.
    /// A client that is done with leaves its place.
    fn serve_channel<'b>(
        &self,
        place: &mut Option<ClientChannel<'b>>,
        channels: &mut impl Channels<'b>,
        answer: &mut Memory<'_>,
        serve: &mut impl Serve,
    ) -> Served {
        let Some(client) = place else {
            return Served::Nothing;
        };
        let served = self.serve_next(client, answer, serve);
        if served == Served::Ended
            && let Some(client) = place.take()
        {
            channels.ended(client);
        }
        served
    }

    fn serve_next(
        &self,
        client: &mut ClientChannel<'_>,
        answer: &mut Memory<'_>,
        serve: &mut impl Serve,
    ) -> Served {
        // What a client sent before it ended is served all the same; nobody
        // reads the answers.
        let is_gone = client.channel.is_hung_up();
        if !is_gone && !client.channel.has_room(answer.size()) {
            return Served::Nothing;
        }
        let message = match client.channel.try_receive() {
            Ok(Some(message)) if message.kind == KIND => message,
            Ok(None) if !is_gone => return Served::Nothing,
            Ok(_) | Err(_) => return Served::Ended,
        };

        let id = message.id;
        let incoming = message.body.map(|body| Incoming {
            words: as_words(body),
            received: message.capabilities,
            object: client.object,
        });
        if let Some(incoming) = &incoming
            && let Some(number) = released(incoming.words)
        {
            client.objects.release(number);
            return Served::Call;
        }
        let objects = Some(&mut client.objects);
        let answered = self.answer(
            incoming,
            Asked::InRing(id as u32),
            objects,
            answer,
            answer.words.len(),
            serve,
        );

        match self.send(client, answer, answered) {
            Err(_) if !is_gone => Served::Ended,
            _ => Served::Call,
        }
    }

    /// Put `answered`, which is in `answer`, into a client's ring. There is room,
    /// so this doesn't wait.
    fn send(
        &self,
        client: &mut ClientChannel<'_>,
        answer: &Memory<'_>,
        answered: Answered,
    ) -> Result<(), sap_channel::Error> {
        let id = u64::from(answered.question);
        let body = as_bytes(&answer.words[..answered.len]);
        let sent = client
            .channel
            .send_with(KIND, id, body, answer.gives.as_slice());
        self.delete_moved(answer);
        sent
    }

    /// Serve a call that came through the kernel: what to reply, or nothing yet if
    /// the answer was postponed.
    fn serve_call<'b>(
        &self,
        call: Call<'_>,
        clients: &mut [Option<ClientChannel<'b>>],
        channels: &mut impl Channels<'b>,
        answer: &mut Memory<'_>,
        serve: &mut impl Serve,
    ) -> Option<ToReply> {
        // What the client sent through its channel comes first, but no more
        // than was there: it may go on sending.
        let mut badges = clients.iter().map(|place| place.as_ref().map(|c| c.badge));
        let place = badges.position(|badge| badge == Some(call.badge));
        let mut is_drained = true;
        let mut has_channel = false;
        if let Some(place) = place {
            let client = &mut clients[place];
            let most = client.as_ref().map_or(0, |c| c.channel.max_messages());
            // Once more, to hear that a client that is gone has no more.
            for _ in 0..=most {
                if self.serve_channel(client, channels, answer, serve) != Served::Call {
                    break;
                }
            }
            let len = answer.size();
            is_drained = client.as_ref().is_none_or(|c| c.channel.has_room(len));
            has_channel = client.is_some();
        }

        // A client's first call after it opened a channel says so.
        if call.label == label::IN_RING
            && !has_channel
            && let Some(free) = clients.iter_mut().find(|place| place.is_none())
        {
            *free = channels.accept(call.badge);
            has_channel = free.is_some();
        }

        Some(match call.label {
            label::IN_RING if has_channel => ToReply::empty(label::IN_RING),
            label::IN_RING => ToReply::empty(label::NO_CHANNEL),
            // A capability to a connection is to nothing else: without the
            // connection it mustn't be taken for a client of the export's.
            _ if !has_channel && call.badge >= parent::CONNECTION_BADGES => {
                ToReply::empty(label::NO_CHANNEL)
            }
            label::MESSAGE if !is_drained => ToReply::empty(label::BUSY),
            other => {
                let mut client = place.and_then(|place| clients[place].as_mut());
                let incoming = Incoming {
                    words: call.words,
                    received: call.arrived.received(),
                    object: client.as_ref().map_or(Some(call.badge), |c| c.object),
                };
                let incoming = (other == label::MESSAGE).then_some(incoming);

                // What the kernel's REPLY takes, or, with a channel, its ring:
                // as it is drained, there is room for any answer.
                let longest = match client {
                    Some(_) => answer.words.len(),
                    None => MAX_MESSAGE_LENGTH,
                };
                let objects = client.as_deref_mut().map(|client| &mut client.objects);
                let question = Asked::ByKernel(call.reply);
                let answered = self.answer(incoming, question, objects, answer, longest, serve);
                if answered.is_postponed {
                    return None;
                }
                if let Some(client) = client
                    && answered.len > MAX_MESSAGE_LENGTH
                {
                    return Some(ToReply::empty(match self.send(client, answer, answered) {
                        Ok(()) => label::IN_RING,
                        Err(_) => label::NO_CHANNEL,
                    }));
                }
                ToReply {
                    label: label::MESSAGE,
                    answered: Some(answered),
                    arrived: call.arrived,
                }
            }
        })
    }

    /// The answer to the call in `incoming`, if that is one, on a connection with
    /// `objects` or none: what `serve` makes of it, written into `memory`, of
    /// `longest` words at most. How the call was `asked` says what it answers.
    fn answer(
        &self,
        incoming: Option<Incoming<'_>>,
        asked: Asked,
        mut objects: Option<&mut Objects<'_>>,
        memory: &mut Memory<'_>,
        longest: usize,
        serve: &mut impl Serve,
    ) -> Answered {
        let endpoint = self.endpoint;
        let hosting = Hosting::new(endpoint, self.space, self.outgoing, objects.as_deref());
        let object = incoming.as_ref().and_then(|incoming| incoming.object);
        let request = incoming.map(|incoming| Request::read(incoming.words, incoming.received));

        let readable = request.as_ref().and_then(Option::as_ref);
        let question = match asked {
            Asked::InRing(question) => question,
            Asked::ByKernel(_) => readable.map_or(0, Request::question),
        };
        let words = &mut memory.words[..longest];
        let answer = Answer::new(words, &mut memory.gives, question, hosting);
        let mut request = match request {
            Some(Some(request)) => request,
            Some(None) => return answer.exception(&Exception::failed("not a call")),
            None => {
                let reason = "not a call the server can take";
                return answer.exception(&Exception::failed(reason));
            }
        };

        let is_on_connection = request.target == TARGET && request.method.interface == INTERFACE;
        if is_on_connection && let Some(objects) = objects.as_deref_mut() {
            request.host = Some(Host {
                endpoint,
                space: self.space,
                objects: None,
            });
            return objects.serve(endpoint, &request, answer);
        }

        let badge = match request.target {
            TARGET => object,
            number => {
                let objects = objects.as_deref();
                objects.and_then(|objects| objects.badge(number, endpoint))
            }
        };
        let Some(badge) = badge else {
            return answer.exception(&Exception::failed("not an object of the connection's"));
        };
        request.badge = badge;
        if let Asked::ByKernel(reply) = asked {
            request.reply = Some(reply);
        }
        request.room = longest - RETURN_WORDS;
        request.host = Some(Host {
            endpoint,
            space: self.space,
            objects: objects.as_deref(),
        });
        let answered = serve.call(&request, answer);
        drop(request);

        if let Some(objects) = objects {
            for (number, badge) in memory.gives.numbered() {
                objects.give(number, badge);
            }
        }
        answered
    }

    /// Reply to the last call, whose answer is in `answer`, and receive the
    /// next.
    fn reply_and_receive(
        &self,
        reply: ToReply,
        reply_object: usize,
        answer: &mut Memory<'_>,
        words: &mut [u64],
    ) -> Result<endpoint::Received, Error> {
        if reply.answered.is_none() || answer.gives.as_slice().is_empty() {
            let len = reply.len();
            drop(reply.arrived);
            return endpoint::reply_recv(
                self.endpoint,
                reply_object,
                reply.label,
                &as_kernel_words(answer.words)[..len],
                &[],
                as_kernel_words(words),
            );
        }
        self.reply(reply, reply_object, answer);
        endpoint::recv(self.endpoint, reply_object, as_kernel_words(words))
    }

    /// Reply to the last call, whose answer is in `answer`.
    fn reply(&self, reply: ToReply, reply_object: usize, answer: &mut Memory<'_>) {
        let words = &as_kernel_words(answer.words)[..reply.len()];
        let gives = match reply.answered {
            Some(_) => answer.gives.as_slice(),
            None => &[],
        };
        let _ = endpoint::reply(reply_object, reply.label, words, gives);
        if reply.answered.is_some() {
            self.delete_moved(answer);
        }
        // Only now, since the answer may give what arrived with the call.
        drop(reply.arrived);
    }

    /// Delete the capabilities an answer should have moved and couldn't: the
    /// client had no room for them.
    fn delete_moved(&self, answer: &Memory<'_>) {
        let gives = answer.gives.as_slice().iter();
        for give in gives.filter(|give| give.moved) {
            let _ = SlotRef::new(self.space, give.cptr).delete();
        }
    }
}

/// Where the answer being given is: its message, and the capabilities to send
/// with it. The next one is written over it.
struct Memory<'a> {
    words: &'a mut [u64],
    gives: Gives,
}

impl Memory<'_> {
    /// The longest answer, in bytes.
    fn size(&self) -> usize {
        size_of_val(self.words)
    }
}

/// What should be a call, however it came.
struct Incoming<'m> {
    words: &'m [u64],
    received: Received,
    /// The badge of the object that number 0 is, if it is one.
    object: Option<usize>,
}

/// How a call was made, and with that where its answer goes.
#[derive(Clone, Copy)]
enum Asked {
    /// In the ring, as the question with this number.
    InRing(u32),
    /// By the kernel, with this reply object.
    ByKernel(usize),
}

/// A call received on the endpoint.
struct Call<'m> {
    badge: usize,
    label: usize,
    words: &'m [u64],
    arrived: Arrived,
    reply: usize,
}

/// What to reply to the last call.
struct ToReply {
    label: usize,
    /// The answer, if it goes with the reply.
    answered: Option<Answered>,
    /// What came with the call.
    arrived: Arrived,
}

impl ToReply {
    fn empty(label: usize) -> Self {
        ToReply {
            label,
            answered: None,
            arrived: Arrived::none(),
        }
    }

    fn len(&self) -> usize {
        self.answered.map_or(0, |answered| answered.len)
    }
}
