//! The calls of the other machine: what they are on, their answers, and calls on what is
//! in those.
//!
//! It may call the objects in the results of a call before it has them, and pass them on.
//! Such a call waits until the first one is answered. If the object is then one of the
//! other machine's own, the call goes straight back there.
//!
//! The calls on one object become events in the order they were sent, but for one with a
//! capability in its params that isn't there yet, which later ones overtake.
//! TODO: keep those in order too, if something relies on it.

use sap_message::rpc_capnp::{call, message, message_target, promised_answer, return_};
use sap_message::value;
use sap_message::{Exception, Method};

use alloc::vec;

use crate::payload::SMALL;
use crate::tables::{Answer, Asker};
use crate::{CallId, Capability, Connection, Error, Event, Stop, Target, Value};

impl<Object: Clone> Connection<Object> {
    /// Answer the call `id` with `result`. The uses of the other machine's objects in it
    /// are still the caller's.
    pub fn answer(&mut self, id: CallId, result: Result<Value<Object>, Exception>) {
        self.settle_call(id.0, result);
        if let Err(error) = self.settle() {
            // Something that waited for the answer makes no sense with it. It ends the
            // connection as if it had arrived now.
            self.broken = Some(error);
        }
    }

    /// Give the object to begin with, for `question`.
    pub(crate) fn give_first(&mut self, question: u32) -> Result<(), Error> {
        self.answers.begin(question)?;
        // The results are the capability itself.
        let first = Value {
            words: vec![0],
            capabilities: vec![(0, Capability::Ours(self.first.clone()))],
        };
        self.settle_call(question, Ok(first));
        Ok(())
    }

    /// Make the call `call`, which the message with `segments` has, an event, or send it
    /// back to the other machine if that is where its object is.
    pub(crate) fn take_call(
        &mut self,
        segments: &[&[u64]],
        call: call::Reader,
    ) -> Result<(), Stop> {
        let question = call.get_question_id();
        let object = match self.target(call.get_target()?) {
            Ok(object) => Ok(object),
            Err(Stop::Refused(exception)) => Err(exception),
            Err(stop) => return Err(stop),
        };
        // Also if there is nothing to call: what is in them has to be given back.
        let params = match self.read(segments, call.get_params()?) {
            Ok(params) => params,
            Err(Stop::Refused(exception)) => {
                self.settle_call(question, Err(exception));
                return Ok(());
            }
            Err(stop) => return Err(stop),
        };
        let object = match object {
            Ok(object) => object,
            Err(exception) => {
                self.release_all(&params.capabilities);
                self.settle_call(question, Err(exception));
                return Ok(());
            }
        };

        let method = Method {
            interface: call.get_interface_id(),
            ordinal: call.get_method_id(),
        };
        match object {
            Capability::Ours(object) => self.events.push_back(Event::Called {
                id: CallId(question),
                object,
                method,
                params,
            }),
            Capability::Theirs(import) => {
                let asker = Asker::Other(question);
                self.ask(Target::Import(import), method, &params, asker);
                self.release_all(&params.capabilities);
            }
        }
        Ok(())
    }

    /// What `target` is.
    fn target(&self, target: message_target::Reader) -> Result<Capability<Object>, Stop> {
        match target.which()? {
            message_target::ImportedCap(number) => Ok(Capability::Ours(self.exports.get(number)?)),
            message_target::PromisedAnswer(promised) => self.promised(promised?),
        }
    }

    /// The object in the results of an earlier call, which the other machine may use
    /// before it has them. The use of one of its own stays the answer's.
    pub(crate) fn promised(
        &self,
        promised: promised_answer::Reader,
    ) -> Result<Capability<Object>, Stop> {
        let question = promised.get_question_id();
        let results = match self.answers.get(question)? {
            Answer::Pending => return Err(Stop::Later(question)),
            Answer::Results { value, .. } => value,
            Answer::Failed(exception) => return Err(Stop::Refused(*exception)),
        };

        let mut word = Some(0);
        for step in promised.get_transform()? {
            if let promised_answer::op::GetPointerField(field) = step.which()? {
                let field = usize::from(field);
                word = word.and_then(|at| value::field_of(&results.words, at, field));
            }
        }

        let mut capabilities = results.capabilities.iter();
        let found = capabilities.find(|(at, _)| Some(*at) == word);
        let object = found.map(|(_, object)| object.clone());
        let missing = || Exception::failed("the results have no such capability");
        Ok(object.ok_or_else(missing)?)
    }

    /// Answer `question` with `result`, and keep that until the other machine is done
    /// with it. What waits for it is done by `settle`.
    pub(crate) fn settle_call(&mut self, question: u32, result: Result<Value<Object>, Exception>) {
        let is_finished = self.answers.is_finished(question);
        let answer = match result {
            Ok(value) => {
                for (_, capability) in &value.capabilities {
                    self.retain(capability);
                }
                let exports = match is_finished {
                    true => vec![],
                    false => {
                        self.send_value(&value, |message| begin(message, question).init_results())
                    }
                };
                Answer::Results { value, exports }
            }
            Err(exception) => {
                if !is_finished {
                    self.send(SMALL, |message| {
                        exception.write(begin(message, question).init_exception());
                    });
                }
                Answer::Failed(exception)
            }
        };
        if is_finished {
            // Nobody waits for it, but the other machine hears when its number is free.
            self.send(SMALL, |message| {
                begin(message, question).set_canceled(());
            });
        }
        self.answers.set(question, answer);
        self.answered.push_back(question);
    }

    /// The other machine is done with the answer to `question`, and with the objects it
    /// got in it if `release` says so. It may say that before there is one: what it called
    /// on the results before goes on.
    pub(crate) fn finish(&mut self, question: u32, release: bool) -> Result<(), Error> {
        if let Answer::Results { exports, .. } = self.answers.finish(question)?
            && release
        {
            for number in core::mem::take(exports) {
                self.exports.release(number, 1)?;
            }
        }
        // Unless something still waits for `settle` to look at it.
        if !self.answered.contains(&question) {
            self.forget_if_finished(question)?;
        }
        Ok(())
    }

    /// Drop the answer to `question`, if there is one and the other machine is done with
    /// it.
    pub(crate) fn forget_if_finished(&mut self, question: u32) -> Result<(), Error> {
        if let Some(Answer::Results { value, .. }) = self.answers.take_finished(question) {
            self.release_all(&value.capabilities);
        }
        Ok(())
    }

    /// Echo `embargo`: the other machine has found that `target`, which it called here, is
    /// an object of its own, and calls it directly once it has back all the calls it made
    /// here. Those were sent before this.
    pub(crate) fn echo(
        &mut self,
        embargo: u32,
        target: message_target::Reader,
    ) -> Result<(), Stop> {
        let Ok(Capability::Theirs(import)) = self.target(target) else {
            return Err(Error::Malformed("an embargo on an object of sap's").into());
        };
        self.send(SMALL, |message| {
            let mut echo = message.init_disembargo();
            echo.reborrow().init_target().set_imported_cap(import.0);
            echo.init_context().set_receiver_loopback(embargo);
        });
        Ok(())
    }
}

/// Begin the answer to `question`. Objects in its params are given back one by one
/// (`Connection::release`): not every implementation takes it that they are with this.
fn begin(message: message::Builder, question: u32) -> return_::Builder {
    let mut answer = message.init_return();
    answer.set_answer_id(question);
    answer.set_release_param_caps(false);
    answer
}
