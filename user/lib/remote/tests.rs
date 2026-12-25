//! The protocol, message by message. `sap-linux` has checks against another
//! implementation of it.

use std::rc::Rc;

use capnp::message::{Reader, SegmentArray};
use sap_message::rpc_capnp::{cap_descriptor, message, payload, return_};
use sap_message::value::EMPTY_STRUCT;
use sap_message::{Exception, Method, as_bytes, reader_options};

use crate::payload::write;
use crate::{Capability, Connection, Error, Event, Import, Question, Target, Value, stream};

/// An object, which is a number.
type Number = Rc<u32>;

/// The methods of one: give a new one, one higher, in the first pointer field of the
/// results; give back the params; and fail.
const NEXT: u16 = 0;
const ECHO: u16 = 1;
const FAIL: u16 = 2;

const INTERFACE: u64 = 0x1234_5678_9abc_def0;

/// The number the first object has.
const FIRST: u32 = 10;

const LONGEST: usize = 100;

/// A connection that answers each call when it comes.
struct Served {
    connection: Connection<Number>,
    /// Those calls: the number, and the method.
    calls: Vec<(u32, u16)>,
}

impl Served {
    fn new() -> Self {
        Served {
            connection: Connection::new(Rc::new(FIRST), LONGEST),
            calls: Vec::new(),
        }
    }

    fn receive(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.connection.receive(bytes)?;
        while let Some(event) = self.connection.next_event() {
            let Event::Called {
                id,
                object,
                method,
                params,
            } = event
            else {
                panic!("nothing was asked");
            };
            assert_eq!(method.interface, INTERFACE);
            self.calls.push((*object, method.ordinal));
            let result = match method.ordinal {
                NEXT => Ok(one(Capability::Ours(Rc::new(*object + 1)))),
                ECHO => Ok(params.clone()),
                _ => Err(Exception::failed("as asked")),
            };
            self.connection.answer(id, result);
            self.connection.release_all(&params.capabilities);
        }
        Ok(())
    }

    /// How much this end has of each kind: exports, imports, answers and questions.
    fn counts(&self) -> [usize; 4] {
        counts(&self.connection)
    }
}

fn counts(connection: &Connection<Number>) -> [usize; 4] {
    [
        connection.exports.count(),
        connection.imports.count(),
        connection.answers.count(),
        connection.questions.count(),
    ]
}

/// A struct with one pointer, which is `capability`.
fn one(capability: Capability<Number>) -> Value<Number> {
    Value {
        words: vec![1 << 48, 0],
        capabilities: vec![(1, capability)],
    }
}

fn empty() -> Value<Number> {
    Value {
        words: vec![EMPTY_STRUCT],
        capabilities: Vec::new(),
    }
}

/// The bytes of the message that `build` writes.
fn message(build: impl FnOnce(message::Builder)) -> Vec<u8> {
    let mut bytes = Vec::new();
    stream::append(&mut bytes, &write(LONGEST, build));
    bytes
}

fn bootstrap(question: u32) -> Vec<u8> {
    message(|message| message.init_bootstrap().set_question_id(question))
}

/// What a call is on.
enum On {
    Number(u32),
    /// The first pointer field, if there is one, of the results of a question.
    Answer(u32, Option<u16>),
}

/// A call with the params that `build` writes.
fn call(question: u32, on: On, method: u16, build: impl FnOnce(payload::Builder)) -> Vec<u8> {
    message(|message| {
        let mut call = message.init_call();
        call.set_question_id(question);
        call.set_interface_id(INTERFACE);
        call.set_method_id(method);
        let mut target = call.reborrow().init_target();
        match on {
            On::Number(number) => target.set_imported_cap(number),
            On::Answer(question, field) => {
                let mut promised = target.init_promised_answer();
                promised.set_question_id(question);
                if let Some(field) = field {
                    let mut step = promised.init_transform(1).get(0);
                    step.set_get_pointer_field(field);
                }
            }
        }
        build(call.init_params());
    })
}

fn finish(question: u32, release: bool) -> Vec<u8> {
    message(|message| {
        let mut finish = message.init_finish();
        finish.set_question_id(question);
        finish.set_release_result_caps(release);
    })
}

/// What an answer says.
#[derive(Debug, PartialEq)]
enum Said {
    /// Results with sap's objects of these numbers.
    Results(Vec<u32>),
    Failed(String),
    Unimplemented,
    /// Not an answer: an object of the other machine's isn't used any more.
    Released {
        object: u32,
        count: u32,
    },
    Aborted(String),
}

/// What `served` has to send, each with the question it answers.
fn answers(served: &mut Served) -> Vec<(u32, Said)> {
    let mut input = stream::Input::new(1000);
    input.add(&served.connection.take_output()).unwrap();
    let mut answers = Vec::new();
    while let Some(message) = input.next().unwrap() {
        answers.push(said(&message.segments()));
    }
    answers
}

fn said(segments: &[&[u64]]) -> (u32, Said) {
    let bytes: Vec<&[u8]> = segments.iter().map(|words| as_bytes(words)).collect();
    let reader = Reader::new(SegmentArray::new(&bytes), reader_options(1000));
    let failed =
        |reason: Result<capnp::text::Reader, _>| reason.unwrap().to_str().unwrap().to_owned();
    match reader
        .get_root::<message::Reader>()
        .unwrap()
        .which()
        .unwrap()
    {
        message::Unimplemented(_) => (0, Said::Unimplemented),
        message::Abort(why) => (0, Said::Aborted(failed(why.unwrap().get_reason()))),
        message::Return(answer) => {
            let answer = answer.unwrap();
            let said = match answer.which().unwrap() {
                return_::Results(results) => {
                    let table = results.unwrap().get_cap_table().unwrap();
                    let numbers = table
                        .iter()
                        .filter_map(|entry| match entry.which().unwrap() {
                            cap_descriptor::SenderHosted(number) => Some(number),
                            cap_descriptor::ReceiverHosted(_) => None,
                            _ => panic!("another kind of capability"),
                        });
                    Said::Results(numbers.collect())
                }
                return_::Exception(why) => Said::Failed(failed(why.unwrap().get_reason())),
                _ => panic!("another kind of answer"),
            };
            (answer.get_answer_id(), said)
        }
        message::Release(release) => {
            let release = release.unwrap();
            let object = release.get_id();
            let count = release.get_reference_count();
            (0, Said::Released { object, count })
        }
        _ => panic!("another kind of message"),
    }
}

/// No params.
fn nothing(_: payload::Builder) {}

/// A client that sends calls on results it doesn't have yet, all at once, and the bytes
/// arrive in pieces of any length.
#[test]
fn calls_before_answers() {
    let mut sent = bootstrap(0);
    sent.extend(call(1, On::Answer(0, None), NEXT, nothing));
    sent.extend(call(2, On::Answer(1, Some(0)), NEXT, nothing));
    sent.extend(call(3, On::Answer(2, Some(0)), FAIL, nothing));
    sent.extend(call(4, On::Answer(3, Some(0)), NEXT, nothing));
    sent.extend(call(5, On::Answer(1, Some(1)), NEXT, nothing));

    for piece in [1, 7, 8, 100, sent.len()] {
        let mut served = Served::new();
        for bytes in sent.chunks(piece) {
            served.receive(bytes).unwrap();
        }
        let failed = |reason: &str| Said::Failed(reason.into());
        let expected = [
            (0, Said::Results(vec![0])),
            (1, Said::Results(vec![1])),
            (2, Said::Results(vec![2])),
            (3, failed("as asked")),
            (4, failed("as asked")),
            (5, failed("the results have no such capability")),
        ];
        // Those that wait for the same answer are answered together.
        let mut answers = answers(&mut served);
        answers.sort_by_key(|(question, _)| *question);
        assert_eq!(answers, expected);
        let calls = [(FIRST, NEXT), (FIRST + 1, NEXT), (FIRST + 2, FAIL)];
        assert_eq!(served.calls, calls);
    }
}

/// Objects are kept until the other machine is done with both the answer that gave them
/// and their numbers.
#[test]
fn releases() {
    let mut served = Served::new();
    served.receive(&bootstrap(0)).unwrap();
    served.receive(&finish(0, false)).unwrap();
    let called = call(1, On::Number(0), NEXT, nothing);
    served.receive(&called).unwrap();
    assert_eq!(served.counts(), [2, 0, 1, 0]);

    // The numbers in the results are released with them, or later.
    served.receive(&finish(1, true)).unwrap();
    assert_eq!(served.counts(), [1, 0, 0, 0]);
    let release = message(|message| {
        let mut release = message.init_release();
        release.set_id(0);
        release.set_reference_count(1);
    });
    served.receive(&release).unwrap();
    assert_eq!(served.counts(), [0; 4]);
    assert_eq!(Rc::strong_count(&served.connection.first), 1);

    served.connection.take_output();
    let again = served.receive(&release);
    assert_eq!(again, Err(Error::Malformed("an object released too often")));
    let aborted = Said::Aborted("an object released too often".into());
    assert_eq!(answers(&mut served), [(0, aborted)]);
}

/// A struct with two capabilities, passed there and back: one of this machine's, and
/// one that is null.
#[test]
fn capabilities_in_params() {
    let echoed = |describe: fn(cap_descriptor::Builder)| {
        let mut served = Served::new();
        served.receive(&bootstrap(0)).unwrap();
        served.connection.take_output();

        let mut bytes = call(1, On::Number(0), ECHO, |mut params| {
            let mut table = params.reborrow().init_cap_table(2);
            describe(table.reborrow().get(0));
            table.reborrow().get(1).set_none(());
            let content = params.init_content();
            // Words that are made pointers below.
            let mut words = content.initn_as::<capnp::primitive_list::Builder<u64>>(2);
            words.set(0, MARK);
            words.set(1, MARK);
        });
        make_capabilities(&mut bytes, [0, 1]);
        served.receive(&bytes).unwrap();
        answers(&mut served).remove(0)
    };

    let own = echoed(|mut entry| entry.set_receiver_hosted(0));
    assert_eq!(own, (1, Said::Results(vec![1])));
    let promised = echoed(|entry| entry.init_receiver_answer().set_question_id(0));
    assert_eq!(promised, (1, Said::Results(vec![1])));
    // One of the other machine's own comes back as that.
    let theirs = echoed(|mut entry| entry.set_sender_hosted(5));
    assert_eq!(theirs, (1, Said::Results(vec![])));
}

const MARK: u64 = 0x5a5a_5a5a_5a5a_5a5a;

/// Make a list of two words that are `MARK`, in the message `bytes`, a struct with two
/// pointers, the capabilities with these indices.
fn make_capabilities(bytes: &mut [u8], indices: [u64; 2]) {
    let (words, _) = bytes.as_chunks_mut::<8>();
    let first = words.iter().position(|word| *word == MARK.to_le_bytes());
    let first = first.expect("the first word");
    words[first] = (3 | indices[0] << 32).to_le_bytes();
    words[first + 1] = (3 | indices[1] << 32).to_le_bytes();

    let is_list = |word: &[u8; 8]| u64::from_le_bytes(*word) >> 32 == 5 | 2 << 3;
    let pointer = words.iter().position(is_list).expect("the pointer to them");
    let offset = u64::from_le_bytes(words[pointer]) & 0xffff_fffc;
    words[pointer] = (offset | 2 << 48).to_le_bytes();
}

/// What this end doesn't know is sent back, and what makes no sense ends the connection.
#[test]
fn other_messages() {
    let mut served = Served::new();
    let unknown = message(|message| {
        message.init_join();
    });
    served.receive(&unknown).unwrap();
    assert_eq!(answers(&mut served), [(0, Said::Unimplemented)]);
    // Which the other machine may do too.
    let back = message(|message| {
        message.init_unimplemented();
    });
    served.receive(&back).unwrap();

    // Params left out are an empty struct.
    served.receive(&bootstrap(0)).unwrap();
    served
        .receive(&call(1, On::Number(0), ECHO, nothing))
        .unwrap();
    assert_eq!(EMPTY_STRUCT & 3, 0);
    let expected = [(0, Said::Results(vec![0])), (1, Said::Results(vec![]))];
    assert_eq!(answers(&mut served), expected);

    let abort = message(|message| message.init_abort().set_reason("done"));
    assert_eq!(served.receive(&abort), Err(Error::Ended));
    assert!(served.connection.take_output().is_empty());
}

#[test]
fn refused() {
    // A long reason is cut off.
    for length in [0, 1, 8, 80, 200] {
        let reason = "x".repeat(length);
        let mut input = stream::Input::new(1000);
        input.add(&crate::refusal(&reason)).unwrap();
        let message = input.next().unwrap().expect("a whole message");
        let (_, Said::Aborted(said)) = said(&message.segments()) else {
            panic!("another kind of message");
        };
        assert!(reason.starts_with(&said) && said.len() >= length.min(80));
        drop(message);
        assert!(input.next().unwrap().is_none(), "and no other");
    }

    let refusal = crate::refusal("this machine isn't for you");
    assert_eq!(Served::new().receive(&refusal), Err(Error::Ended));
}

#[test]
fn malformed() {
    let ends = |bytes: &[u8]| Served::new().receive(bytes).unwrap_err();
    let malformed = Error::Malformed;
    let twice = [bootstrap(0), bootstrap(0)].concat();
    assert_eq!(ends(&twice), malformed("a question with a number in use"));
    let foreign = call(0, On::Number(0), NEXT, nothing);
    assert_eq!(ends(&foreign), malformed("no object has that number"));
    let promised = call(0, On::Answer(7, None), NEXT, nothing);
    assert_eq!(ends(&promised), malformed("no question has that number"));
    assert_eq!(
        ends(&finish(0, true)),
        malformed("no question has that number")
    );

    // One segment, too long; very many; and one of a single word that points past it.
    assert_eq!(ends(&[0, 0, 0, 0, 100, 0, 0, 0]), Error::TooLong);
    assert_eq!(ends(&[255; 8]), Error::TooLong);
    let past = [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0];
    assert_eq!(ends(&past), malformed("a malformed message"));
}

/// Two ends, each with a first object, and all that was sent between them delivered.
struct Pair([Connection<Number>; 2]);

impl Pair {
    fn new() -> Self {
        let end = |first| Connection::new(Rc::new(first), LONGEST);
        Pair([end(FIRST), end(2 * FIRST)])
    }

    fn deliver(&mut self) {
        loop {
            let [here, there] = &mut self.0;
            let (sent, back) = (here.take_output(), there.take_output());
            if sent.is_empty() && back.is_empty() {
                return;
            }
            there.receive(&sent).unwrap();
            here.receive(&back).unwrap();
        }
    }

    /// The next event at `end`, after all is delivered.
    fn event(&mut self, end: usize) -> Event<Number> {
        self.deliver();
        self.0[end].next_event().expect("an event")
    }

    /// The capability in the answer to `question`, which `end` asked.
    fn answered(&mut self, end: usize, question: Question) -> Capability<Number> {
        match self.event(end) {
            Event::Answered {
                question: answered,
                result: Ok(value),
            } if answered == question => value.capabilities[0].1.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn first(&mut self, end: usize) -> Import {
        let question = self.0[end].ask_first();
        match self.answered(end, question) {
            Capability::Theirs(import) => import,
            Capability::Ours(_) => panic!("an object of its own"),
        }
    }

    fn call(&mut self, end: usize, on: Import, method: u16, params: &Value<Number>) -> Question {
        self.0[end].call(Target::Import(on), of(method), params)
    }

    fn assert_empty(&mut self) {
        self.deliver();
        for end in &mut self.0 {
            assert_eq!(counts(end), [0; 4]);
            assert_eq!(Rc::strong_count(&end.first), 1);
            assert!(end.waiting.is_empty() && end.answered.is_empty());
            assert_eq!(end.next_event(), None);
        }
    }
}

fn of(ordinal: u16) -> Method {
    Method {
        interface: INTERFACE,
        ordinal,
    }
}

/// An object of one end is given to the other, called there while the first call isn't
/// answered, and recognised when it comes back.
#[test]
fn both_ways() {
    let mut pair = Pair::new();
    let there = pair.first(0);
    let mine = Rc::new(7);
    let asked = pair.call(0, there, ECHO, &one(Capability::Ours(mine.clone())));

    let Event::Called { id, params, .. } = pair.event(1) else {
        panic!("a call");
    };
    let Capability::Theirs(import) = params.capabilities[0].1 else {
        panic!("an object of the other end's");
    };
    let back = pair.call(1, import, NEXT, &empty());
    let Event::Called {
        id: inner, object, ..
    } = pair.event(0)
    else {
        panic!("a call");
    };
    assert!(Rc::ptr_eq(&object, &mine));
    drop(object);
    pair.0[0].answer(inner, Ok(one(Capability::Ours(Rc::new(8)))));
    let Capability::Theirs(next) = pair.answered(1, back) else {
        panic!("an object of the other end's");
    };

    pair.0[1].answer(id, Ok(params.clone()));
    pair.0[1].release(import);
    let Capability::Ours(returned) = pair.answered(0, asked) else {
        panic!("its own object");
    };
    assert!(Rc::ptr_eq(&returned, &mine));
    drop(returned);

    pair.0[1].release(next);
    pair.0[0].release(there);
    pair.assert_empty();
    assert_eq!(Rc::strong_count(&mine), 1);
}

/// A call on the object that a pending call gives waits for it, and goes back to where
/// that object is, with an embargo after it.
#[test]
fn passed_back() {
    let mut pair = Pair::new();
    let there = pair.first(0);
    let mine = Rc::new(7);
    let first = pair.call(0, there, ECHO, &one(Capability::Ours(mine.clone())));
    let Event::Called { id, params, .. } = pair.event(1) else {
        panic!("a call");
    };

    let on = || On::Answer(first.0, Some(0));
    pair.0[1].receive(&call(100, on(), NEXT, nothing)).unwrap();
    assert_eq!(pair.0[1].next_event(), None);
    pair.0[1].answer(id, Ok(params.clone()));
    pair.0[1].release_all(&params.capabilities);
    let embargo = message(|message| {
        let mut embargo = message.init_disembargo();
        let mut target = embargo.reborrow().init_target().init_promised_answer();
        target.set_question_id(first.0);
        target.init_transform(1).get(0).set_get_pointer_field(0);
        embargo.init_context().set_sender_loopback(3);
    });
    pair.0[1].receive(&embargo).unwrap();

    // The answer, the call, and the embargo.
    let mut input = stream::Input::new(1000);
    input.add(&pair.0[1].take_output()).unwrap();
    let mut kinds = Vec::new();
    while let Some(message) = input.next().unwrap() {
        let segments = message.segments();
        let bytes: Vec<&[u8]> = segments.iter().map(|words| as_bytes(words)).collect();
        let reader = Reader::new(SegmentArray::new(&bytes), reader_options(1000));
        let root = reader.get_root::<message::Reader>().unwrap();
        kinds.push(match root.which().unwrap() {
            message::Return(_) => "answer",
            message::Call(_) => "call",
            message::Disembargo(_) => "embargo",
            _ => "other",
        });
    }
    assert_eq!(kinds, ["answer", "call", "embargo"]);
}

/// A call whose params have an object that isn't there yet, and one that is finished
/// before it is answered: nothing is given back twice, or kept.
#[test]
fn waiting_and_finished() {
    let mut served = Connection::new(Rc::new(FIRST), LONGEST);
    let send = |served: &mut Connection<Number>, bytes: &[u8]| served.receive(bytes).unwrap();
    send(&mut served, &bootstrap(0));
    send(&mut served, &call(1, On::Number(0), NEXT, nothing));
    let Some(Event::Called { id, .. }) = served.next_event() else {
        panic!("a call");
    };

    let mut waits = call(2, On::Number(0), ECHO, |mut params| {
        let mut table = params.reborrow().init_cap_table(2);
        table.reborrow().get(0).set_sender_hosted(5);
        let mut promised = table.get(1).init_receiver_answer();
        promised.set_question_id(1);
        promised.init_transform(1).get(0).set_get_pointer_field(0);
        let content = params.init_content();
        let mut words = content.initn_as::<capnp::primitive_list::Builder<u64>>(2);
        words.set(0, MARK);
        words.set(1, MARK);
    });
    make_capabilities(&mut waits, [0, 1]);
    send(&mut served, &waits);
    assert_eq!(served.next_event(), None);
    assert_eq!(counts(&served), [1, 0, 3, 0]);

    send(&mut served, &finish(1, true));
    served.answer(id, Ok(one(Capability::Ours(Rc::new(FIRST + 1)))));
    let Some(Event::Called { id, params, .. }) = served.next_event() else {
        panic!("a call");
    };
    assert_eq!(params.capabilities.len(), 2);
    assert_eq!(counts(&served), [1, 1, 2, 0]);

    served.answer(id, Err(Exception::failed("as asked")));
    served.release_all(&params.capabilities);
    send(&mut served, &finish(2, true));
    send(&mut served, &finish(0, true));
    assert_eq!(counts(&served), [0; 4]);
}

/// An object that came once and is in the params twice, and one that isn't in them, are
/// given back once each.
#[test]
fn given_back_once() {
    let mut served = Served::new();
    served.receive(&bootstrap(0)).unwrap();
    served.connection.take_output();

    let mut twice = call(1, On::Number(0), FAIL, |mut params| {
        let mut table = params.reborrow().init_cap_table(2);
        table.reborrow().get(0).set_sender_hosted(5);
        table.get(1).set_sender_hosted(6);
        let content = params.init_content();
        let mut words = content.initn_as::<capnp::primitive_list::Builder<u64>>(2);
        words.set(0, MARK);
        words.set(1, MARK);
    });
    make_capabilities(&mut twice, [0, 0]);
    served.receive(&twice).unwrap();
    let released = |object| (0, Said::Released { object, count: 1 });
    let failed = (1, Said::Failed("as asked".into()));
    // The second as soon as the params are read, and the first after the call.
    let expected = [released(6), failed, released(5)];
    assert_eq!(answers(&mut served), expected);
    assert_eq!(served.counts()[1], 0);
}

/// Numbers that were never asked.
#[test]
fn answers_to_nothing() {
    let mut served = Served::new();
    let answer = message(|message| {
        message.init_return().set_answer_id(3);
    });
    let error = served.receive(&answer).unwrap_err();
    assert_eq!(error, Error::Malformed("an answer to no question"));
}
