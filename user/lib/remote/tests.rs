//! The protocol, message by message. `sap-linux` has checks against another
//! implementation of it.

use std::rc::Rc;

use capnp::message::{Reader, SegmentArray};
use sap_message::rpc_capnp::{cap_descriptor, message, payload, return_};
use sap_message::value::EMPTY_STRUCT;
use sap_message::{Exception, Method, as_bytes, reader_options};

use crate::{Connection, Error, Objects, Value, stream, write};

/// Objects that are numbers. A call on one with method 0 gives a new one, one higher, in
/// the first pointer field of the results; with method 1, back its params; any other fails.
struct Numbers {
    calls: Vec<(u32, u16)>,
}

/// The method ids.
const NEXT: u16 = 0;
const ECHO: u16 = 1;
const FAIL: u16 = 2;

const INTERFACE: u64 = 0x1234_5678_9abc_def0;

/// The number the first object has.
const FIRST: u32 = 10;

const LONGEST: usize = 100;

impl Objects for Numbers {
    type Object = Rc<u32>;

    fn call(
        &mut self,
        object: &Rc<u32>,
        method: Method,
        params: &Value<Rc<u32>>,
    ) -> Result<Value<Rc<u32>>, Exception> {
        assert_eq!(method.interface, INTERFACE);
        self.calls.push((**object, method.ordinal));
        match method.ordinal {
            NEXT => Ok(Value {
                // A struct with one pointer.
                words: vec![1 << 48, 0],
                capabilities: vec![(1, Rc::new(**object + 1))],
            }),
            ECHO => Ok(params.clone()),
            _ => Err(Exception::failed("as asked")),
        }
    }
}

fn connection() -> Connection<Numbers> {
    let objects = Numbers { calls: Vec::new() };
    Connection::new(objects, Rc::new(FIRST), LONGEST)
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
    /// Results with the capabilities to these numbers.
    Results(Vec<u32>),
    Failed(String),
    Unimplemented,
    Aborted(String),
}

/// What `connection` has to send, each with the question it answers.
fn answers(connection: &mut Connection<Numbers>) -> Vec<(u32, Said)> {
    let mut input = stream::Input::new(1000);
    input.add(&connection.take_output()).unwrap();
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
                    let numbers = table.iter().map(|entry| match entry.which().unwrap() {
                        cap_descriptor::SenderHosted(number) => number,
                        _ => panic!("another kind of capability"),
                    });
                    Said::Results(numbers.collect())
                }
                return_::Exception(why) => Said::Failed(failed(why.unwrap().get_reason())),
                _ => panic!("another kind of answer"),
            };
            (answer.get_answer_id(), said)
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
        let mut connection = connection();
        for bytes in sent.chunks(piece) {
            connection.receive(bytes).unwrap();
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
        assert_eq!(answers(&mut connection), expected);
        let calls = [(FIRST, NEXT), (FIRST + 1, NEXT), (FIRST + 2, FAIL)];
        assert_eq!(connection.objects().calls, calls);
    }
}

/// Objects are kept until the other machine is done with both the answer that gave them
/// and their numbers.
#[test]
fn releases() {
    let mut connection = connection();
    connection.receive(&bootstrap(0)).unwrap();
    connection.receive(&finish(0, false)).unwrap();
    let called = call(1, On::Number(0), NEXT, nothing);
    connection.receive(&called).unwrap();
    assert_eq!(
        (connection.exports.count(), connection.answers.count()),
        (2, 1)
    );

    // The numbers in the results are released with them, or later.
    connection.receive(&finish(1, true)).unwrap();
    assert_eq!(
        (connection.exports.count(), connection.answers.count()),
        (1, 0)
    );
    let release = message(|message| {
        let mut release = message.init_release();
        release.set_id(0);
        release.set_reference_count(1);
    });
    connection.receive(&release).unwrap();
    assert_eq!(connection.exports.count(), 0);
    assert_eq!(Rc::strong_count(&connection.first), 1);

    connection.take_output();
    let again = connection.receive(&release);
    assert_eq!(again, Err(Error::Malformed("an object released too often")));
    let aborted = Said::Aborted("an object released too often".into());
    assert_eq!(answers(&mut connection), [(0, aborted)]);
}

/// A struct with two capabilities, passed there and back: one of this machine's, and
/// one that is null.
#[test]
fn capabilities_in_params() {
    let echoed = |describe: fn(cap_descriptor::Builder)| {
        let mut connection = connection();
        connection.receive(&bootstrap(0)).unwrap();
        connection.take_output();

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
        make_capabilities(&mut bytes);
        connection.receive(&bytes).unwrap();
        answers(&mut connection).remove(0)
    };

    let own = echoed(|mut entry| entry.set_receiver_hosted(0));
    assert_eq!(own, (1, Said::Results(vec![1])));
    let promised = echoed(|entry| entry.init_receiver_answer().set_question_id(0));
    assert_eq!(promised, (1, Said::Results(vec![1])));
    let theirs = echoed(|mut entry| entry.set_sender_hosted(0));
    let reason = "sap can't call objects of the other machine's yet";
    assert_eq!(theirs, (1, Said::Failed(reason.into())));
}

const MARK: u64 = 0x5a5a_5a5a_5a5a_5a5a;

/// Make a list of two words that are `MARK`, in the message `bytes`, a struct with two
/// pointers, the capabilities 0 and 1.
fn make_capabilities(bytes: &mut [u8]) {
    let (words, _) = bytes.as_chunks_mut::<8>();
    let first = words.iter().position(|word| *word == MARK.to_le_bytes());
    let first = first.expect("the first word");
    words[first] = 3u64.to_le_bytes();
    words[first + 1] = (3u64 | 1 << 32).to_le_bytes();

    let is_list = |word: &[u8; 8]| u64::from_le_bytes(*word) >> 32 == 5 | 2 << 3;
    let pointer = words.iter().position(is_list).expect("the pointer to them");
    let offset = u64::from_le_bytes(words[pointer]) & 0xffff_fffc;
    words[pointer] = (offset | 2 << 48).to_le_bytes();
}

/// What this end doesn't know is sent back, and what makes no sense ends the connection.
#[test]
fn other_messages() {
    let mut connection = connection();
    let unknown = message(|message| message.init_disembargo().init_target().set_imported_cap(0));
    connection.receive(&unknown).unwrap();
    assert_eq!(answers(&mut connection), [(0, Said::Unimplemented)]);
    // Which the other machine may do too.
    let back = message(|message| {
        message.init_unimplemented();
    });
    connection.receive(&back).unwrap();

    // Params left out are an empty struct.
    connection.receive(&bootstrap(0)).unwrap();
    connection
        .receive(&call(1, On::Number(0), ECHO, nothing))
        .unwrap();
    assert_eq!(EMPTY_STRUCT & 3, 0);
    let expected = [(0, Said::Results(vec![0])), (1, Said::Results(vec![]))];
    assert_eq!(answers(&mut connection), expected);

    let abort = message(|message| message.init_abort().set_reason("done"));
    assert_eq!(connection.receive(&abort), Err(Error::Ended));
    assert!(connection.take_output().is_empty());
}

#[test]
fn malformed() {
    let ends = |bytes: &[u8]| connection().receive(bytes).unwrap_err();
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
