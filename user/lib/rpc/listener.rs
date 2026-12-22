//! The server's side: an endpoint whose badged capabilities are its objects,
//! and the channels of the clients that have one. The server waits for all of
//! them at once, in one receive on the endpoint, to which signals of the
//! channels come too, through the notification bound to its thread.
//!
//! Calls are served one at a time, each client's in the order it made them.
//! A client can't hold the server up: while there is no room for an answer
//! in a client's ring, the client's calls stay where they are.
//! TODO: answering a call later, with a reply object for each still open.

use sap_channel::Channel;
use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::abi::syscall::recv_source;
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;
use sap_sys::sys::Error;

use crate::Exception;
use crate::capabilities::{Arrived, Window};
use crate::connection::KIND;
use crate::direct::{TARGET, as_kernel_words, label};
use crate::message::{Answer, Answered, Request, as_bytes, as_words};

/// A server's endpoint, and what serving it takes.
#[derive(Clone, Copy, Debug)]
pub struct Listener {
    /// The capability to receive on.
    pub endpoint: usize,
    /// A reply object.
    pub reply: usize,
    /// The process's root CNode, where the capabilities given in answers are.
    pub space: usize,
    /// Where the capabilities in params arrive. What `serve` leaves there is
    /// deleted once the call is answered.
    pub window: Window,
}

/// The channel of one client.
pub struct ClientChannel<'b> {
    /// The badge of the capability the client calls the server with.
    pub badge: usize,
    pub channel: Channel<'b>,
    /// The bit of the server's notification that says that the client is
    /// gone. Its doorbell may be any other: the server looks at every channel
    /// when it wakes.
    pub hang_up: usize,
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
    /// ring holds. When a client is gone, its place in `clients` is empty.
    ///
    /// With `clients`, the notification they signal has to be bound to this
    /// thread.
    pub fn run(
        &self,
        clients: &mut [Option<ClientChannel<'_>>],
        answer: &mut [u64],
        mut serve: impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Error {
        assert!(answer.len() >= MAX_MESSAGE_LENGTH);
        let mut words = [0u64; MAX_MESSAGE_LENGTH];
        endpoint::set_receive_window(self.window.space, self.window.first, self.window.count);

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
                        self.serve_channel(client, answer, &mut serve);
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
                    waiting = Some(self.serve_call(call, clients, answer, &mut serve));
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
    fn serve_channel(
        &self,
        place: &mut Option<ClientChannel<'_>>,
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> Served {
        let Some(client) = place else {
            return Served::Nothing;
        };
        let served = self.serve_next(client, answer, serve);
        if served == Served::Ended {
            *place = None;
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
        let question = id as u32;
        let answered = match message.body {
            Some(body) => {
                let received = message.capabilities;
                let request = Request::read(as_words(body), TARGET, client.badge, received);
                answer_to(request.as_ref(), question, answer, serve)
            }
            None => Answer::new(answer, question)
                .exception(&Exception::failed("longer than the server takes")),
        };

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
    fn serve_call(
        &self,
        call: Call<'_>,
        clients: &mut [Option<ClientChannel<'_>>],
        answer: &mut [u64],
        serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
    ) -> ToReply {
        // What the client sent through its channel comes first, but no more
        // than was there: it may go on sending.
        let mut badges = clients.iter().map(|place| place.as_ref().map(|c| c.badge));
        let place = badges.position(|badge| badge == Some(call.badge));
        let mut is_drained = true;
        if let Some(place) = place {
            let client = &mut clients[place];
            let most = client.as_ref().map_or(0, |c| c.channel.max_messages());
            for _ in 0..most {
                if self.serve_channel(client, answer, serve) != Served::Call {
                    break;
                }
            }
            let len = size_of_val(answer);
            is_drained = client.as_ref().is_none_or(|c| c.channel.has_room(len));
        }

        match call.label {
            label::IN_RING if place.is_some() => ToReply::empty(label::IN_RING),
            label::MESSAGE if !is_drained => ToReply::empty(label::BUSY),
            other => {
                let request = (other == label::MESSAGE)
                    .then(|| {
                        let received = call.arrived.received();
                        Request::read(call.words, TARGET, call.badge, received)
                    })
                    .flatten();
                let question = request.as_ref().map_or(0, Request::question);
                // What the kernel's REPLY takes.
                let answer = &mut answer[..MAX_MESSAGE_LENGTH];
                ToReply {
                    label: label::MESSAGE,
                    answered: Some(answer_to(request.as_ref(), question, answer, serve)),
                    arrived: call.arrived,
                }
            }
        }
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

/// What `serve` makes of `request`, or, if there is none in the message that
/// asked `question`, that it isn't one.
fn answer_to(
    request: Option<&Request<'_>>,
    question: u32,
    answer: &mut [u64],
    serve: &mut impl FnMut(&Request<'_>, Answer<'_>) -> Answered,
) -> Answered {
    let answer = Answer::new(answer, question);
    match request {
        Some(request) => serve(request, answer),
        None => answer.exception(&Exception::failed("not a call on this object")),
    }
}
