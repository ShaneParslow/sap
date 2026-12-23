//! The server's side: an endpoint whose badged capabilities are its objects,
//! and the channels of the clients that have one. The server waits for all of
//! them at once, in one receive on the endpoint, to which signals of the
//! channels come too, through the notification bound to its thread.
//!
//! Calls are served one at a time, each client's in the order it made them.
//! A client can't hold the server up: while there is no room for an answer
//! in a client's ring, the client's calls stay where they are.
//! TODO: answering a call later, with a reply object for each still open.

use sap_channel::{Channel, Received};
use sap_process::parent;
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::abi::syscall::recv_source;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;
use sap_sys::sys::Error;

use crate::Exception;
use crate::capabilities::{Arrived, Host, Window};
use crate::connection::KIND;
use crate::direct::{TARGET, as_kernel_words, label};
use crate::message::{Answer, Answered, Request, as_bytes, as_words, released};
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
        mut serve: impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Error {
        assert!(answer.len() >= MAX_MESSAGE_LENGTH);
        let mut words = [0u64; MAX_MESSAGE_LENGTH];
        let first = SlotRef::new(self.window.space, self.window.first);
        endpoint::set_receive_window(first, self.window.count);

        // The answer to the last call, to send with the next receive.
        let mut waiting: Option<ToReply> = None;
        loop {
            let len = size_of_val(answer);
            let is_idle = clients.iter_mut().flatten().fold(true, |idle, client| {
                client.channel.prepare_to_sleep(len) && idle
            });
            let received = match (is_idle, waiting.take()) {
                (true, Some(reply)) => self.reply_and_receive(reply, answer, &mut words),
                (true, None) => {
                    endpoint::recv(self.endpoint, self.reply, as_kernel_words(&mut words))
                }
                (false, reply) => {
                    if let Some(reply) = reply {
                        self.reply(reply, answer);
                    }
                    for client in clients.iter_mut() {
                        self.serve_channel(client, channels, answer, &mut serve);
                    }
                    endpoint::nb_recv(self.endpoint, self.reply, as_kernel_words(&mut words))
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
                    let call = Call {
                        badge: message.badge,
                        label: message.info.label(),
                        words: &words[..message.info.length()],
                        arrived,
                    };
                    waiting = Some(self.serve_call(call, clients, channels, answer, &mut serve));
                }
                recv_source::NOTIFICATION => {
                    for client in clients.iter_mut().flatten() {
                        if message.badge & client.hang_up != 0 {
                            client.channel.hang_up();
                        }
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
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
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
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Served {
        // What a client sent before it ended is served all the same; nobody
        // reads the answers.
        let is_gone = client.channel.is_hung_up();
        if !is_gone && !client.channel.has_room(size_of_val(answer)) {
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
        let answered = self.answer(incoming, id as u32, objects, answer, serve);

        let gives = answered.gives.as_slice();
        let body = as_bytes(&answer[..answered.len]);
        // There is room, so this doesn't wait.
        let sent = client.channel.send_with(KIND, id, body, gives);
        self.delete_moved(&answered);
        match sent {
            Err(_) if !is_gone => Served::Ended,
            _ => Served::Call,
        }
    }

    /// Serve a call that came through the kernel: what to reply.
    fn serve_call<'b>(
        &self,
        call: Call<'_>,
        clients: &mut [Option<ClientChannel<'b>>],
        channels: &mut impl Channels<'b>,
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> ToReply {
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
            let len = size_of_val(answer);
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

        match call.label {
            label::IN_RING if has_channel => ToReply::empty(label::IN_RING),
            label::IN_RING => ToReply::empty(label::NO_CHANNEL),
            // A capability to a connection is to nothing else: without the
            // connection it mustn't be taken for a client of the export's.
            _ if !has_channel && call.badge >= parent::CONNECTION_BADGES => {
                ToReply::empty(label::NO_CHANNEL)
            }
            label::MESSAGE if !is_drained => ToReply::empty(label::BUSY),
            other => {
                let client = place.and_then(|place| clients[place].as_mut());
                let incoming = Incoming {
                    words: call.words,
                    received: call.arrived.received(),
                    object: client.as_ref().map_or(Some(call.badge), |c| c.object),
                };
                let incoming = (other == label::MESSAGE).then_some(incoming);
                let question = incoming.as_ref().and_then(Incoming::question);
                let objects = client.map(|client| &mut client.objects);
                // What the kernel's REPLY takes.
                let answer = &mut answer[..MAX_MESSAGE_LENGTH];
                let question = question.unwrap_or(0);
                ToReply {
                    label: label::MESSAGE,
                    answered: Some(self.answer(incoming, question, objects, answer, serve)),
                    arrived: call.arrived,
                }
            }
        }
    }

    /// The answer to `question`, asked by the call in `incoming`, if that is
    /// one: what `serve` makes of it, on a connection with `objects` or none.
    fn answer(
        &self,
        incoming: Option<Incoming<'_>>,
        question: u32,
        mut objects: Option<&mut Objects<'_>>,
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Answered {
        let endpoint = self.endpoint;
        let hosting = Hosting::new(endpoint, self.space, self.outgoing, objects.as_deref());
        let answer = Answer::new(answer, question, hosting);
        let Some(incoming) = incoming else {
            return answer.exception(&Exception::failed("not a call the server can take"));
        };
        let Some(mut request) = Request::read(incoming.words, incoming.received) else {
            return answer.exception(&Exception::failed("not a call"));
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
            TARGET => incoming.object,
            number => {
                let objects = objects.as_deref();
                objects.and_then(|objects| objects.badge(number, endpoint))
            }
        };
        let Some(badge) = badge else {
            return answer.exception(&Exception::failed("not an object of the connection's"));
        };
        request.badge = badge;
        request.host = Some(Host {
            endpoint,
            space: self.space,
            objects: objects.as_deref(),
        });
        let answered = serve(&request, answer);
        drop(request);

        if let Some(objects) = objects {
            for (number, badge) in answered.gives.numbered() {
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
        answer: &mut [u64],
        words: &mut [u64],
    ) -> Result<endpoint::Received, Error> {
        if !reply.has_gives() {
            let len = reply.len();
            drop(reply.arrived);
            return endpoint::reply_recv(
                self.endpoint,
                self.reply,
                reply.label,
                &as_kernel_words(answer)[..len],
                &[],
                as_kernel_words(words),
            );
        }
        self.reply(reply, answer);
        endpoint::recv(self.endpoint, self.reply, as_kernel_words(words))
    }

    /// Reply to the last call, whose answer is in `answer`.
    fn reply(&self, reply: ToReply, answer: &mut [u64]) {
        let words = &as_kernel_words(answer)[..reply.len()];
        let answered = reply.answered.as_ref();
        let gives = answered.map_or(&[][..], |answered| answered.gives.as_slice());
        let _ = endpoint::reply(self.reply, reply.label, words, gives);
        if let Some(answered) = answered {
            self.delete_moved(answered);
        }
        // Only now, since the answer may give what arrived with the call.
        drop(reply.arrived);
    }

    /// Delete the capabilities an answer should have moved and couldn't: the
    /// client had no room for them.
    fn delete_moved(&self, answered: &Answered) {
        for give in answered.gives.as_slice().iter().filter(|give| give.moved) {
            let _ = SlotRef::new(self.space, give.cptr).delete();
        }
    }
}

/// What should be a call, however it came.
struct Incoming<'m> {
    words: &'m [u64],
    received: Received,
    /// The badge of the object that number 0 is, if it is one.
    object: Option<usize>,
}

impl Incoming<'_> {
    fn question(&self) -> Option<u32> {
        let request = Request::read(self.words, self.received)?;
        Some(request.question())
    }
}

/// A message received on the endpoint.
struct Call<'m> {
    badge: usize,
    label: usize,
    words: &'m [u64],
    arrived: Arrived,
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
        self.answered.as_ref().map_or(0, |answered| answered.len)
    }

    fn has_gives(&self) -> bool {
        let answered = self.answered.as_ref();
        answered.is_some_and(|answered| !answered.gives.as_slice().is_empty())
    }
}
