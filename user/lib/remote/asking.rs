//! The calls that this end makes on objects of the other machine's.

use alloc::vec::Vec;

use sap_message::rpc_capnp::{message, return_};
use sap_message::{Exception, Method};

use crate::payload::SMALL;
use crate::tables::{Asked, Asker};
use crate::{Connection, Error, Event, Question, Stop, Target, Value};

impl<Object: Clone> Connection<Object> {
    /// Ask for the object that the other machine gives whoever connects: a value that is
    /// that capability by itself.
    pub fn ask_first(&mut self) -> Question {
        let question = self.questions.add(Asked::new(Asker::This));
        self.send(SMALL, |message| {
            message.init_bootstrap().set_question_id(question);
        });
        Question(question)
    }

    /// Call `method` of `target` with `params`. The uses of the other machine's objects
    /// among those are still the caller's.
    pub fn call(&mut self, target: Target, method: Method, params: &Value<Object>) -> Question {
        Question(self.ask(target, method, params, Asker::This))
    }

    /// The same for `asker`: the number of the question.
    pub(crate) fn ask(
        &mut self,
        target: Target,
        method: Method,
        params: &Value<Object>,
        asker: Asker,
    ) -> u32 {
        let question = self.questions.add(Asked::new(asker));
        let exports = self.send_value(params, |message| {
            let mut call = message.init_call();
            call.set_question_id(question);
            call.set_interface_id(method.interface);
            call.set_method_id(method.ordinal);
            let mut to = call.reborrow().init_target();
            match target {
                Target::Import(import) => to.set_imported_cap(import.0),
                Target::Asked(asked) => to.init_promised_answer().set_question_id(asked.0),
            }
            call.init_params()
        });
        self.questions.set_exports(question, exports);
        question
    }

    /// Take `answer`, which the message with `segments` has: an event, or the answer to a
    /// call of the other machine's that was passed on.
    pub(crate) fn take_return(
        &mut self,
        segments: &[&[u64]],
        answer: return_::Reader,
    ) -> Result<(), Stop> {
        let question = answer.get_answer_id();
        self.questions.get(question)?;
        let result = match answer.which()? {
            return_::Results(results) => match self.read(segments, results?) {
                Ok(value) => Ok(value),
                Err(Stop::Refused(exception)) => Err(exception),
                Err(stop) => return Err(stop),
            },
            return_::Exception(exception) => Err(Exception::read(exception?)),
            _ => Err(Exception::failed("an answer of a kind sap doesn't know")),
        };

        let asked = self.questions.remove(question)?;
        if answer.get_release_param_caps() {
            for number in asked.exports {
                self.exports.release(number, 1)?;
            }
        }
        // The objects in it are in use here now, each until it is released.
        self.send(SMALL, |message| {
            let mut finish = message.init_finish();
            finish.set_question_id(question);
            finish.set_release_result_caps(false);
        });
        self.answered_by_other(question, asked.asker, result);
        Ok(())
    }

    /// Hand the `result` of `question` to `asker`.
    fn answered_by_other(
        &mut self,
        question: u32,
        asker: Asker,
        result: Result<Value<Object>, Exception>,
    ) {
        match asker {
            Asker::This => self.events.push_back(Event::Answered {
                question: Question(question),
                result,
            }),
            Asker::Other(call) => {
                let uses = match &result {
                    Ok(value) => value.capabilities.clone(),
                    Err(_) => Vec::new(),
                };
                self.settle_call(call, result);
                self.release_all(&uses);
            }
        }
    }

    /// The other machine sent back `sent`, a message of a kind it doesn't know. If that
    /// asked something, there won't be another answer.
    pub(crate) fn not_understood(&mut self, sent: message::Reader) -> Result<(), Error> {
        let question = match sent.which() {
            Ok(message::Call(call)) => call?.get_question_id(),
            Ok(message::Bootstrap(bootstrap)) => bootstrap?.get_question_id(),
            // It can do without the others.
            _ => return Ok(()),
        };
        let asked = self.questions.remove(question)?;
        for number in asked.exports {
            self.exports.release(number, 1)?;
        }
        self.answered_by_other(question, asked.asker, Err(Exception::unimplemented()));
        Ok(())
    }
}
