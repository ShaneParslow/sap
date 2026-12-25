//! Servers of `Gate` (`interfaces/test/gate.capnp`), which answer calls later: one by
//! itself, and one that asks another for its answers, and never waits for it
//! (`sap_rpc::Asker`).

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::gate_capnp::gate::{open_params, open_results, pass_params, pass_results};
use sap_interfaces::methods::gate as methods;
use sap_interfaces::rpc::gate::{self, Client};
use sap_process::{Startup, process_slot};
use sap_rpc::{
    Answer, Answered, Answers, Arrival, Asker, Error, Exception, Give, Import, Kind, Listener,
    MAX_CAPABILITIES, Question, Request, Serve, Waiting, Window,
};
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, MAX_ANSWER, Room};
use sap_rt::objects::Pool;
use sap_rt::slots;

use crate::Peer;
use crate::calls::start_runtime;
use crate::channels::long_buffers;

/// What a call is answered with.
enum Results {
    Passed(Vec<u8>),
    Opened(u32),
    Failed(Exception),
}

/// Where a server has its answers from.
enum Source<'b> {
    /// Itself: the calls that wait to be let through, in order, each with the number and
    /// size it asked for, and how many more may pass.
    Own {
        held: VecDeque<(Waiting, u8, usize)>,
        open: u32,
    },
    /// Another gate, asked on a channel, until that is gone.
    Other(Option<Box<Other<'b>>>),
}

/// The other gate, and what was asked of it.
struct Other<'b> {
    asker: Asker<'b>,
    gate: Import,
    passes: Vec<(Question<pass_results::Owned>, Waiting)>,
    opens: Vec<(Question<open_results::Owned>, Waiting)>,
}

struct Service<'b> {
    source: Source<'b>,
    /// The calls to answer.
    ready: VecDeque<(Waiting, Results)>,
    replies: Pool,
}

/// Serve, holding calls until they are let through.
pub fn serve(peer: Peer, startup: &'static Startup) {
    start_runtime(startup);
    let source = Source::Own {
        held: VecDeque::new(),
        open: 0,
    };
    listen(peer, source);
}

/// Serve, with the answers of the gate that the import after `peer.endpoint` calls.
pub fn relay(peer: Peer, startup: &'static Startup) {
    start_runtime(startup);
    let place = slots::alloc_range(Room::slots(1)).expect("peer: slots");
    let room = Room::new(place, 1).expect("peer: room for a channel");
    let [buffer, words] = long_buffers();

    let other = peer.endpoint + 1;
    let opened = room.open_asker(0, other, Window::NONE, buffer);
    let mut asker = opened.expect("peer: a channel to the other gate");
    let gate = asker.adopt(Give::copy(other), words);
    let source = Source::Other(Some(Box::new(Other {
        asker,
        gate: gate.expect("peer: its capability to the other gate"),
        passes: Vec::new(),
        opens: Vec::new(),
    })));
    listen(peer, source);
}

fn listen(peer: Peer, source: Source<'_>) {
    const OBJECTS: usize = 4;

    let mut service = Service {
        source,
        ready: VecDeque::new(),
        replies: Pool::new(object::REPLY),
    };
    let listener = Listener {
        endpoint: peer.endpoint,
        reply: service.next_reply(),
        space: process_slot::CNODE,
        outgoing: 0,
        window: Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_CAPABILITIES).expect("peer: slots"),
            count: MAX_CAPABILITIES,
        },
    };
    let mut channels = Acceptor::new(OBJECTS);
    channels.hear_parent().expect("peer: its notification");
    listener.run_with(&mut channels, &mut vec![0; MAX_ANSWER], &mut service);
}

impl Serve for Service<'_> {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        if request.method.interface != gate::INTERFACE {
            return answer.exception(&Exception::new(Kind::Unimplemented, "not a gate's"));
        }
        let held = match usize::from(request.method.ordinal) {
            methods::PASS => self.pass(request),
            methods::OPEN => self.open(request),
            _ => Err(Exception::new(Kind::Unimplemented, "no such method")),
        };
        match held {
            Ok(()) => answer.postponed(),
            Err(exception) => answer.exception(&exception),
        }
    }

    /// The other gate answered, or is gone.
    fn signalled(&mut self) {
        let Source::Other(source) = &mut self.source else {
            return;
        };
        let Some(other) = source else {
            return;
        };
        let mut words = vec![0; MAX_ANSWER];
        let is_there = loop {
            match other.asker.next(&mut words) {
                Ok(Some(arrival)) => self.ready.extend(other.take(arrival)),
                Ok(None) => break true,
                Err(_) => break false,
            }
        };
        if !is_there && let Some(other) = source.take() {
            let passes = other.passes.into_iter().map(|(_, waiting)| waiting);
            let opens = other.opens.into_iter().map(|(_, waiting)| waiting);
            let failed = |waiting| (waiting, Results::Failed(gone()));
            self.ready.extend(passes.chain(opens).map(failed));
        }
    }

    fn sleeps(&mut self) -> bool {
        match &mut self.source {
            Source::Other(Some(other)) => other.asker.sleeps(),
            _ => true,
        }
    }

    fn woke(&mut self, signals: u64) {
        if let Source::Other(Some(other)) = &mut self.source {
            other.asker.woke(signals);
        }
    }

    fn has_answers(&self) -> bool {
        !self.ready.is_empty()
    }

    fn answer_waiting(&mut self, answers: &mut Answers<'_, '_, '_>) {
        for _ in 0..self.ready.len() {
            let Some((waiting, results)) = self.ready.pop_front() else {
                return;
            };
            match answers.give(waiting, |answer| write(answer, &results)) {
                Ok(Some(reply)) => self.replies.give_back(reply),
                Ok(None) => {}
                // Its client has no room.
                Err(waiting) => self.ready.push_back((waiting, results)),
            }
        }
    }

    fn client_ended(&mut self, badge: u64) {
        let waits = |waiting: &Waiting| waiting.client() != Some(badge);
        self.ready.retain(|(waiting, _)| waits(waiting));
        if let Source::Own { held, .. } = &mut self.source {
            held.retain(|(waiting, ..)| waits(waiting));
        }
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("peer: a reply object")
    }
}

impl Service<'_> {
    fn pass(&mut self, request: &Request<'_>) -> Result<(), Exception> {
        let params = request.params::<pass_params::Owned>()?;
        let (number, size) = (params.get_number(), params.get_size());
        match &mut self.source {
            Source::Own { held, .. } => held.push_back((request.wait(), number, size as usize)),
            Source::Other(other) => {
                let other = other.as_mut().ok_or_else(gone)?;
                let mut words = [0; 32];
                let question = other.client().start_pass(&mut words, |mut params, _| {
                    params.set_number(number);
                    params.set_size(size);
                });
                let question = question.map_err(not_asked)?;
                other.passes.push((question, request.wait()));
            }
        }
        self.let_through();
        Ok(())
    }

    fn open(&mut self, request: &Request<'_>) -> Result<(), Exception> {
        let count = request.params::<open_params::Owned>()?.get_count();
        match &mut self.source {
            Source::Own { held, open } => {
                *open += count;
                let waited = Results::Opened(held.len() as u32);
                self.ready.push_back((request.wait(), waited));
            }
            Source::Other(other) => {
                let other = other.as_mut().ok_or_else(gone)?;
                let mut words = [0; 32];
                let question = other
                    .client()
                    .start_open(&mut words, |mut params, _| params.set_count(count));
                let question = question.map_err(not_asked)?;
                other.opens.push((question, request.wait()));
            }
        }
        self.let_through();
        Ok(())
    }

    /// Let as many of its own calls through as may pass.
    fn let_through(&mut self) {
        let Source::Own { held, open } = &mut self.source else {
            return;
        };
        while *open > 0
            && let Some((waiting, number, size)) = held.pop_front()
        {
            *open -= 1;
            let passed = Results::Passed(vec![number; size]);
            self.ready.push_back((waiting, passed));
        }
    }
}

impl<'b> Other<'b> {
    fn client(&mut self) -> Client<sap_rpc::OnAsker<'_, 'b>> {
        Client(self.asker.object(&self.gate))
    }

    /// The call that `arrival` answers, and what with.
    fn take(&mut self, arrival: Arrival<'_>) -> Option<(Waiting, Results)> {
        let mut passes = self.passes.iter();
        if let Some(i) = passes.position(|(question, _)| arrival.answers(question)) {
            let (question, waiting) = self.passes.swap_remove(i);
            let passed = arrival.results(question).and_then(|reply| {
                let results = reply.get()?;
                let data = results.get_data().map_err(|_| Error::Malformed)?;
                Ok(data.to_vec())
            });
            return Some((waiting, passed.map_or_else(failed, Results::Passed)));
        }

        let mut opens = self.opens.iter();
        let i = opens.position(|(question, _)| arrival.answers(question))?;
        let (question, waiting) = self.opens.swap_remove(i);
        let opened = arrival
            .results(question)
            .and_then(|reply| Ok(reply.get()?.get_waiting()));
        Some((waiting, opened.map_or_else(failed, Results::Opened)))
    }
}

/// Answer with `results`, or say that they are too long for the client.
fn write(answer: Answer<'_>, results: &Results) -> Answered {
    match results {
        Results::Passed(data) if data.len() / size_of::<u64>() + 2 > answer.room() => {
            answer.exception(&Exception::failed("too long"))
        }
        Results::Passed(data) => answer.results::<pass_results::Owned>(|mut results, _| {
            results.set_data(data);
            Ok(())
        }),
        Results::Opened(waited) => answer.results::<open_results::Owned>(|mut results, _| {
            results.set_waiting(*waited);
            Ok(())
        }),
        Results::Failed(exception) => answer.exception(exception),
    }
}

fn gone() -> Exception {
    Exception::new(Kind::Disconnected, "the other gate is gone")
}

fn not_asked(_: Error) -> Exception {
    Exception::failed("the other gate can't be asked now")
}

/// What a call is answered with whose own failed.
fn failed(error: Error) -> Results {
    Results::Failed(match error {
        Error::Exception(exception) => exception,
        _ => gone(),
    })
}
