//! Calls that a server answers later, whichever way they came: by the kernel or on a
//! channel. A server that has nothing to answer a call with yet keeps what `Request::wait`
//! gives, a `Waiting`, and ends the call with `Answer::postponed`. Once it has something,
//! `Serve::has_answers` says so, and its listener calls `Serve::answer_waiting`, which
//! answers through `Answers::give`.
//!
//! An answer on a channel needs room in the client's ring. While there is none the call goes
//! on waiting, and the listener asks again when there is.
//!
//! `Request::postpone` is the same for calls by the kernel alone, whose answers need no room:
//! those can be given at any time, by any part of the server.

use sap_sys::abi::message::MAX_MESSAGE_LENGTH;
use sap_sys::endpoint;

use crate::direct::label;
use crate::listener::{ClientChannel, Listener, Memory};
use crate::message::{Answer, Answered};
use crate::objects::Hosting;

/// A call whose caller waits for its answer.
#[must_use = "its caller waits until it is answered"]
#[derive(Debug)]
pub struct Waiting {
    /// The reply object, if it came by the kernel.
    pub(crate) reply: Option<usize>,
    /// The badge of the client's channel, if it has one. A call that didn't come by the
    /// kernel came on that.
    pub(crate) channel: Option<u64>,
    pub(crate) question: u32,
}

impl Waiting {
    /// The badge of its client's channel, if it has one: once that has ended
    /// (`Serve::client_ended`), nobody waits any more.
    pub fn client(&self) -> Option<u64> {
        self.channel
    }
}

/// What answers calls that wait: the listener's channels, and its memory for an answer.
pub struct Answers<'a, 'b, 'm> {
    pub(crate) listener: &'a Listener,
    pub(crate) clients: &'a mut [Option<ClientChannel<'b>>],
    pub(crate) memory: &'a mut Memory<'m>,
}

impl Answers<'_, '_, '_> {
    /// Answer the call that waits as `waiting` with what `write` makes of it, of
    /// `Answer::room` words at most. Returns the slot of the reply object it had, if it had
    /// one, which can be used again. If there is no room for an answer now, `waiting`
    /// comes back, and nothing was written.
    ///
    /// Nothing is written either for a client that is gone.
    pub fn give(
        &mut self,
        waiting: Waiting,
        write: impl FnOnce(Answer<'_>) -> Answered,
    ) -> Result<Option<usize>, Waiting> {
        let size = self.memory.size();
        let has_badge = |client: &&mut ClientChannel| Some(client.badge) == waiting.channel;
        let mut client = self.clients.iter_mut().flatten().find(has_badge);
        let has_room = client.as_ref().is_some_and(|c| c.channel.has_room(size));
        let longest = match (waiting.reply, &client) {
            (_, Some(_)) if has_room => self.memory.words.len(),
            // What the kernel's REPLY takes.
            (Some(_), _) => MAX_MESSAGE_LENGTH,
            (None, Some(_)) => {
                if let Some(client) = client {
                    client.is_owed_answer = true;
                }
                return Err(waiting);
            }
            (None, None) => return Ok(None),
        };

        let Listener {
            endpoint,
            space,
            outgoing,
            ..
        } = *self.listener;
        let objects = client.as_ref().map(|client| &client.objects);
        let hosting = Hosting::new(endpoint, space, outgoing, objects);
        let words = &mut self.memory.words[..longest];
        let answer = Answer::new(words, &mut self.memory.gives, waiting.question, hosting);
        let answered = write(answer);
        if let Some(client) = &mut client {
            for (number, badge) in self.memory.gives.numbered() {
                client.objects.give(number, badge);
            }
        }

        let Some(reply) = waiting.reply else {
            // A client that broke its rules is found out when it is served next.
            if let Some(client) = client {
                let _ = self.listener.send(client, self.memory, answered);
            }
            return Ok(None);
        };
        if let Some(client) = client
            && answered.len > MAX_MESSAGE_LENGTH
        {
            let label = match self.listener.send(client, self.memory, answered) {
                Ok(()) => label::IN_RING,
                Err(_) => label::NO_CHANNEL,
            };
            let _ = endpoint::reply(reply, label, &[], &[]);
        } else {
            let message = &self.memory.words[..answered.len];
            // Nobody hears it if the caller is gone.
            let gives = self.memory.gives.as_slice();
            let _ = endpoint::reply(reply, label::MESSAGE, message, gives);
            self.listener.delete_moved(self.memory);
        }
        Ok(Some(reply))
    }
}
