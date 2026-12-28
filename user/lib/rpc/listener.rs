//! The server's side: an endpoint whose badged capabilities are its objects,
//! and the channels of the clients that have one. The server waits for all of
//! them at once, in one receive on the endpoint, to which signals of the
//! channels come too, through the notification bound to its thread.
//!
//! Calls are served one at a time, each client's in the order it made them.
//! A client can't hold the server up: while there is no room for an answer
//! in a client's ring, the client's calls stay where they are.
//!
//! A server may also answer a call later (`crate::waiting`), and take messages on
//! its endpoint that aren't calls, such as the kernel's about faults
//! (`Serve::message`).
//!
//! A server with something to do at some time has a timer signal the same
//! notification, with `signal::OWN`, and hears of it between calls (`Serve`). A driver
//! has its device's interrupts do that.

use sap_channel::{Channel, Give, Received, signal};
use sap_message::as_bytes;
use sap_process::parent;
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::abi::syscall::recv_source;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;
use sap_sys::sys::Error;

use crate::Exception;
use crate::capabilities::{Arrived, Gives, Host, Window};
use crate::connection::KIND;
use crate::direct::{TARGET, label};
use crate::message::{Answer, Answered, RETURN_WORDS, Request, as_words, released};
use crate::objects::{Hosting, INTERFACE, Objects};
use crate::waiting::Answers;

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
    pub badge: u64,
    pub channel: Channel<'b>,
    /// The badge of the object the channel was made for, if it was made for
    /// one, and the others that the client uses.
    pub object: Option<u64>,
    pub objects: Objects<'b>,
    /// The bit of the server's notification that says that the client is
    /// gone. Its doorbell may be any other: the server looks at every channel
    /// when it wakes.
    pub hang_up: u64,
    /// Whether the ring had no room for an answer that is ready (`Answers::give`), since the
    /// server last woke.
    pub is_owed_answer: bool,
}

/// A server's channels, and where they come from and go to.
pub trait Channels<'b> {
    /// Those there are, each in a place of its own. The notification they signal is
    /// bound to the listening thread.
    fn clients(&mut self) -> &mut [Option<ClientChannel<'b>>];

    /// Add the channel that the client with `badge` says it opened: whether there is
    /// one and it could be taken.
    fn accept(&mut self, badge: u64) -> bool;

    /// The server starts to listen: hear of the channels that clients open from now on
    /// (`signal::OPENED`), if there may be any, and accept those there are.
    fn start(&mut self) {}

    /// Accept the channels that clients opened, or have the clients hear that they can't
    /// be.
    fn accept_opened(&mut self) {}

    /// The channel `client`, which was in place `place`, ended: its client is gone, or
    /// broke its rules.
    fn ended(&mut self, place: usize, client: ClientChannel<'b>);
}

/// For a server whose clients open none.
pub struct NoChannels;

impl Channels<'static> for NoChannels {
    fn clients(&mut self) -> &mut [Option<ClientChannel<'static>>] {
        &mut []
    }

    fn accept(&mut self, _: u64) -> bool {
        false
    }

    fn ended(&mut self, _: usize, _: ClientChannel<'static>) {}
}

/// For a server with one client whose channel is there from the start, and no others.
pub struct OneChannel<'b>(pub Option<ClientChannel<'b>>);

impl<'b> Channels<'b> for OneChannel<'b> {
    fn clients(&mut self) -> &mut [Option<ClientChannel<'b>>] {
        core::slice::from_mut(&mut self.0)
    }

    fn accept(&mut self, _: u64) -> bool {
        false
    }

    fn ended(&mut self, _: usize, _: ClientChannel<'b>) {}
}

/// What a server does between receives.
pub trait Serve {
    /// Answer a call.
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered;

    /// Something of the server's own signalled. A timer may have done so for a deadline
    /// that was replaced since.
    fn signalled(&mut self);

    /// The thread is about to sleep: whether the server has nothing of its own to do before
    /// that. If it has, `signalled` follows. A server that asks others while it serves
    /// (`Asker`) has them say so.
    fn sleeps(&mut self) -> bool {
        true
    }

    /// The thread is awake, because of `signals` if any: every bit that the notification
    /// had.
    fn woke(&mut self, _signals: u64) {}

    /// The server is to save what it wants to keep and exit, now or after more calls. Only
    /// one that says it can finish (`Component.finishes`) hears this.
    fn finish(&mut self) {}

    /// Take a message that arrived through the kernel, if it isn't meant as a call, and
    /// say with `answer` what becomes of it. The capabilities that came with it are in the
    /// listener's window, and what is left there is deleted.
    fn message(&mut self, _message: &Message<'_>, answer: PlainAnswer) -> PlainAnswered {
        answer.is_call()
    }

    /// The client with the channel that `Request::client` told by `badge` is gone.
    fn client_ended(&mut self, _badge: u64) {}

    /// Whether there are answers to calls that wait (`Request::wait`), as far as the server
    /// knows: their clients may have no room for them yet.
    fn has_answers(&self) -> bool {
        false
    }

    /// Answer calls that wait, as many as there are answers for. Asked only when there are
    /// some, and again as long as there are.
    fn answer_waiting(&mut self, _answers: &mut Answers<'_, '_, '_>) {}

    /// A reply object for what is to come, after the answer to a call by the kernel, or to a
    /// plain message, was postponed, which keeps the last one.
    fn next_reply(&mut self) -> usize {
        unreachable!("a server that postpones answers has more reply objects")
    }
}

/// A message received on the endpoint, as the kernel delivers it.
pub struct Message<'m> {
    /// The badge of the capability it was sent with.
    pub badge: u64,
    pub label: usize,
    pub words: &'m [u64],
    /// How many capabilities came with it.
    pub capabilities: usize,
}

/// The answer to a plain message (`Serve::message`), to be given in one of these ways: a
/// sender that is left waiting has the reply object, and the server could receive nothing
/// more with it.
#[must_use]
pub struct PlainAnswer {
    reply: usize,
    /// `Listener::space`, where what it gives is.
    space: usize,
}

/// What became of a plain message.
#[must_use]
pub struct PlainAnswered(Outcome);

enum Outcome {
    IsCall,
    Sent,
    Later,
}

impl PlainAnswer {
    /// Not at all: the message is meant as a call.
    pub fn is_call(self) -> PlainAnswered {
        PlainAnswered(Outcome::IsCall)
    }

    /// Reply with `label`, `words` and the capabilities `gives`. Of those that are moved,
    /// what the sender has no room for is deleted. Nothing happens if nobody waits for it.
    ///
    /// To a fault, the label says whether the thread goes on (`sap_abi::fault`).
    pub fn reply(self, label: usize, words: &[u64], gives: &[Give]) -> PlainAnswered {
        let _ = endpoint::reply(self.reply, label, words, gives);
        for give in gives.iter().filter(|give| give.moved) {
            let _ = SlotRef::new(self.space, give.cptr).delete();
        }
        PlainAnswered(Outcome::Sent)
    }

    /// Later: the server replies itself, on the reply object in the slot that is returned,
    /// which it has from now on. It needs another for what comes next (`Serve::next_reply`).
    pub fn later(self) -> (usize, PlainAnswered) {
        (self.reply, PlainAnswered(Outcome::Later))
    }
}

/// For a server that only answers calls: what does.
struct Calls<F>(F);

impl<F: FnMut(&Request<'_>, Answer<'_>) -> Answered> Serve for Calls<F> {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        (self.0)(request, answer)
    }

    fn signalled(&mut self) {}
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
    /// `channels` has the channels of clients, and provides those they open.
    pub fn run<'b>(
        &self,
        channels: &mut impl Channels<'b>,
        answer: &mut [u64],
        serve: impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Error {
        self.run_with(channels, answer, &mut Calls(serve))
    }

    /// The same for a server that does more: `serve` also hears of signals of its own
    /// (`signal::OWN`), which have to go to the notification bound to this thread.
    pub fn run_with<'b>(
        &self,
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
        channels.start();

        // The answer to the last call, to send with the next receive.
        let mut waiting: Option<ToReply> = None;
        let mut reply_object = self.reply;
        loop {
            if serve.has_answers() {
                // They are written over the last one.
                if let Some(reply) = waiting.take() {
                    self.reply(reply, reply_object, answer);
                }
                serve.answer_waiting(&mut Answers {
                    listener: self,
                    clients: channels.clients(),
                    memory: answer,
                });
            }

            let len = answer.size();
            let mut is_idle = true;
            for client in channels.clients().iter_mut().flatten() {
                is_idle &= client.channel.prepare_to_sleep(len);
                // There may be room since: then no signal comes to say so.
                is_idle &= !(client.is_owed_answer && client.channel.has_room(len));
            }
            let has_own = !serve.sleeps();
            is_idle &= !has_own;
            let received = match (is_idle, waiting.take()) {
                (true, Some(reply)) => {
                    self.reply_and_receive(reply, reply_object, answer, &mut words)
                }
                (true, None) => endpoint::recv(self.endpoint, reply_object, &mut words),
                (false, reply) => {
                    if let Some(reply) = reply {
                        self.reply(reply, reply_object, answer);
                    }
                    for place in 0..channels.clients().len() {
                        self.serve_channel(place, channels, answer, serve);
                    }
                    endpoint::nb_recv(self.endpoint, reply_object, &mut words)
                }
            };
            for client in channels.clients().iter_mut().flatten() {
                client.channel.woke();
                client.is_owed_answer = false;
            }
            serve.woke(match &received {
                Ok(message) if message.source == recv_source::NOTIFICATION => message.badge,
                _ => 0,
            });
            if has_own {
                serve.signalled();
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
                        words: &words[..message.info.length()],
                        capabilities: arrived.received().len(),
                    };
                    let plain = PlainAnswer {
                        reply: reply_object,
                        space: self.space,
                    };
                    match serve.message(&received, plain).0 {
                        Outcome::IsCall => {}
                        Outcome::Sent => continue,
                        Outcome::Later => {
                            reply_object = serve.next_reply();
                            continue;
                        }
                    }

                    let call = Call {
                        badge: message.badge,
                        label: message.info.label(),
                        words: &words[..message.info.length()],
                        arrived,
                        reply: reply_object,
                    };
                    waiting = self.serve_call(call, channels, answer, serve);
                    if waiting.is_none() {
                        reply_object = serve.next_reply();
                    }
                }
                recv_source::NOTIFICATION => {
                    for client in channels.clients().iter_mut().flatten() {
                        if message.badge & client.hang_up != 0 {
                            client.channel.hang_up();
                        }
                    }
                    if message.badge & signal::OPENED != 0 {
                        channels.accept_opened();
                    }
                    if message.badge & signal::OWN != 0 {
                        serve.signalled();
                    }
                    if message.badge & signal::FINISH != 0 {
                        serve.finish();
                    }
                }
                _ => {}
            }
        }
    }

    /// Serve the next call in the ring of the client in place `place`, if there is one
    /// and room to answer it. A client that is done with leaves its place.
    fn serve_channel<'b>(
        &self,
        place: usize,
        channels: &mut impl Channels<'b>,
        answer: &mut Memory<'_>,
        serve: &mut impl Serve,
    ) -> Served {
        let Some(client) = &mut channels.clients()[place] else {
            return Served::Nothing;
        };
        let served = self.serve_next(client, answer, serve);
        if served == Served::Ended
            && let Some(client) = channels.clients()[place].take()
        {
            let badge = client.badge;
            channels.ended(place, client);
            serve.client_ended(badge);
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
            channel: Some(client.badge),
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

        let sent = match answered.is_postponed {
            true => Ok(()),
            false => self.send(client, answer, answered),
        };
        // Only now, since the answer may give what arrived with the call.
        client.channel.delete_capabilities();
        match sent {
            Err(_) if !is_gone => Served::Ended,
            _ => Served::Call,
        }
    }

    /// Put `answered`, which is in `answer`, into a client's ring. There is room,
    /// so this doesn't wait.
    pub(crate) fn send(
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
        channels: &mut impl Channels<'b>,
        answer: &mut Memory<'_>,
        serve: &mut impl Serve,
    ) -> Option<ToReply> {
        // What the client sent through its channel comes first, but no more
        // than was there: it may go on sending.
        let has_badge = |client: &ClientChannel| client.badge == call.badge;
        let mut places = channels.clients().iter().map(Option::as_ref);
        let place = places.position(|client| client.is_some_and(has_badge));
        let mut is_drained = true;
        let mut has_channel = false;
        if let Some(place) = place {
            let client = &channels.clients()[place];
            let most = client.as_ref().map_or(0, |c| c.channel.max_messages());
            // Once more, to hear that a client that is gone has no more.
            for _ in 0..=most {
                if self.serve_channel(place, channels, answer, serve) != Served::Call {
                    break;
                }
            }
            let len = answer.size();
            let client = &channels.clients()[place];
            is_drained = client.as_ref().is_none_or(|c| c.channel.has_room(len));
            has_channel = client.is_some();
        }

        // A client that wants to know whether the server took its channel calls. The signal
        // that there is one may come later.
        if call.label == label::IN_RING && !has_channel {
            has_channel = channels.accept(call.badge);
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
                let mut client = place.and_then(|place| channels.clients()[place].as_mut());
                let incoming = Incoming {
                    words: call.words,
                    received: call.arrived.received(),
                    object: client.as_ref().map_or(Some(call.badge), |c| c.object),
                    channel: client.as_ref().map(|client| client.badge),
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
        let channel = incoming.as_ref().and_then(|incoming| incoming.channel);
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
        request.channel = channel;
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
                &answer.words[..len],
                &[],
                words,
            );
        }
        self.reply(reply, reply_object, answer);
        endpoint::recv(self.endpoint, reply_object, words)
    }

    /// Reply to the last call, whose answer is in `answer`.
    fn reply(&self, reply: ToReply, reply_object: usize, answer: &mut Memory<'_>) {
        let words = &answer.words[..reply.len()];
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
    pub(crate) fn delete_moved(&self, answer: &Memory<'_>) {
        let gives = answer.gives.as_slice().iter();
        for give in gives.filter(|give| give.moved) {
            let _ = SlotRef::new(self.space, give.cptr).delete();
        }
    }
}

/// Where the answer being given is: its message, and the capabilities to send
/// with it. The next one is written over it.
pub(crate) struct Memory<'a> {
    pub words: &'a mut [u64],
    pub gives: Gives,
}

impl Memory<'_> {
    /// The longest answer, in bytes.
    pub fn size(&self) -> usize {
        size_of_val(self.words)
    }
}

/// What should be a call, however it came.
struct Incoming<'m> {
    words: &'m [u64],
    received: Received,
    /// The badge of the object that number 0 is, if it is one.
    object: Option<u64>,
    /// The badge of its client's channel, if it has one.
    channel: Option<u64>,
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
    badge: u64,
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
