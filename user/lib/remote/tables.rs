//! What the two ends of a connection remember of each other, by number: the objects of
//! this machine that the other may call (`Exports`), and of the other that this one uses
//! (`Imports`); the other's calls (`Answers`), and this one's (`Questions`).
//!
//! A number that isn't in the tables ends the connection, as the two ends then disagree
//! on what was said.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use sap_message::Exception;

use crate::{Error, Import, Value};

/// The objects the other machine was given.
pub struct Exports<Object> {
    /// Each with how many times it was sent and not released.
    entries: BTreeMap<u32, (Object, u32)>,
    /// The number of the next.
    next: u32,
}

impl<Object: Clone> Exports<Object> {
    pub fn new() -> Self {
        Exports {
            entries: BTreeMap::new(),
            next: 0,
        }
    }

    /// Give it `object`: by which number. An object sent twice has two.
    pub fn add(&mut self, object: Object) -> u32 {
        while self.entries.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let number = self.next;
        self.entries.insert(number, (object, 1));
        self.next = number.wrapping_add(1);
        number
    }

    pub fn get(&self, number: u32) -> Result<Object, Error> {
        let entry = self.entries.get(&number);
        let entry = entry.ok_or(Error::Malformed("no object has that number"))?;
        Ok(entry.0.clone())
    }

    /// The other machine doesn't use `number` any more, as many times as `count` says.
    pub fn release(&mut self, number: u32, count: u32) -> Result<(), Error> {
        const TOO_OFTEN: Error = Error::Malformed("an object released too often");
        let entry = self.entries.get_mut(&number).ok_or(TOO_OFTEN)?;
        entry.1 = entry.1.checked_sub(count).ok_or(TOO_OFTEN)?;
        if entry.1 == 0 {
            self.entries.remove(&number);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

/// How the other machine's objects are used here.
#[derive(Default)]
pub struct Imports(BTreeMap<Import, Uses>);

struct Uses {
    /// How many times the other machine has sent the object that it hasn't been told are
    /// over. At least one, and no more than there are uses.
    received: usize,
    /// How many uses there are here.
    count: usize,
}

impl Imports {
    /// `import` was sent: one more use.
    pub fn receive(&mut self, import: Import) {
        let uses = self.0.entry(import).or_insert(Uses {
            received: 0,
            count: 0,
        });
        uses.received += 1;
        uses.count += 1;
    }

    /// One more use of `import`, which there is a use of.
    pub fn retain(&mut self, import: Import) {
        let uses = self.0.get_mut(&import);
        uses.expect("remote: an object in use").count += 1;
    }

    /// One use of `import` less: how many of the times it was sent are over with that, to
    /// tell the other machine. It keeps the object while one isn't.
    pub fn release(&mut self, import: Import) -> u32 {
        let uses = self.0.get_mut(&import);
        let uses = uses.expect("remote: an object in use");
        uses.count -= 1;
        let over = uses.received.saturating_sub(uses.count);
        uses.received -= over;

        if uses.count == 0 {
            self.0.remove(&import);
        }
        // It is one at most: there were no more than uses before.
        over as u32
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.0.len()
    }
}

/// The answer to a call of the other machine's.
pub enum Answer<Object> {
    /// There is none yet.
    Pending,
    /// The results, for calls on what is in them, and the numbers by which the other
    /// machine got this one's objects in them.
    Results {
        value: Value<Object>,
        exports: Vec<u32>,
    },
    Failed(Exception),
}

/// The other machine's calls, by the numbers it gave them, until they are answered and it
/// has no more use for the answer.
pub struct Answers<Object>(BTreeMap<u32, Entry<Object>>);

struct Entry<Object> {
    answer: Answer<Object>,
    /// The other machine has no more use for it.
    is_finished: bool,
}

const NO_QUESTION: Error = Error::Malformed("no question has that number");
const UNASKED: Error = Error::Malformed("an answer to no question");

impl<Object> Answers<Object> {
    pub fn new() -> Self {
        Answers(BTreeMap::new())
    }

    /// There is a new call `question`, a number that must not be in use.
    pub fn begin(&mut self, question: u32) -> Result<(), Error> {
        if self.0.contains_key(&question) {
            return Err(Error::Malformed("a question with a number in use"));
        }
        let entry = Entry {
            answer: Answer::Pending,
            is_finished: false,
        };
        self.0.insert(question, entry);
        Ok(())
    }

    /// `question`, a call without an answer, has this one.
    pub fn set(&mut self, question: u32, answer: Answer<Object>) {
        let entry = self.0.get_mut(&question);
        let entry = entry.expect("remote: a call is answered once");
        assert!(
            matches!(entry.answer, Answer::Pending),
            "remote: a call is answered once"
        );
        entry.answer = answer;
    }

    pub fn get(&self, question: u32) -> Result<&Answer<Object>, Error> {
        let entry = self.0.get(&question);
        entry.map(|entry| &entry.answer).ok_or(NO_QUESTION)
    }

    /// The other machine has no more use for the answer to `question`.
    pub fn finish(&mut self, question: u32) -> Result<&mut Answer<Object>, Error> {
        let entry = self.0.get_mut(&question);
        let entry = entry.filter(|entry| !entry.is_finished);
        let entry = entry.ok_or(NO_QUESTION)?;
        entry.is_finished = true;
        Ok(&mut entry.answer)
    }

    pub fn is_finished(&self, question: u32) -> bool {
        let entry = self.0.get(&question);
        entry.is_some_and(|entry| entry.is_finished)
    }

    /// Remove the answer to `question`, if there is one that has no more use.
    pub fn take_finished(&mut self, question: u32) -> Option<Answer<Object>> {
        let entry = self.0.get(&question)?;
        if !entry.is_finished || matches!(entry.answer, Answer::Pending) {
            return None;
        }
        self.0.remove(&question).map(|entry| entry.answer)
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.0.len()
    }
}

/// Who a question of this end's is for.
#[derive(Clone, Copy)]
pub enum Asker {
    /// Whoever has the connection.
    This,
    /// The other machine: it is a call of its own, by its number, on an object of its own.
    Other(u32),
}

/// A question that isn't answered yet.
pub struct Asked {
    pub asker: Asker,
    /// The numbers by which the other machine got this one's objects in the params.
    pub exports: Vec<u32>,
}

impl Asked {
    pub fn new(asker: Asker) -> Self {
        Asked {
            asker,
            exports: Vec::new(),
        }
    }
}

/// The questions of this end's that aren't answered yet, by their numbers.
#[derive(Default)]
pub struct Questions {
    asked: BTreeMap<u32, Asked>,
    /// The number of the next.
    next: u32,
}

impl Questions {
    /// Add a question: its number.
    pub fn add(&mut self, asked: Asked) -> u32 {
        while self.asked.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let number = self.next;
        self.asked.insert(number, asked);
        self.next = number.wrapping_add(1);
        number
    }

    pub fn set_exports(&mut self, question: u32, exports: Vec<u32>) {
        if let Some(asked) = self.asked.get_mut(&question) {
            asked.exports = exports;
        }
    }

    pub fn get(&self, question: u32) -> Result<&Asked, Error> {
        self.asked.get(&question).ok_or(UNASKED)
    }

    pub fn remove(&mut self, question: u32) -> Result<Asked, Error> {
        self.asked.remove(&question).ok_or(UNASKED)
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.asked.len()
    }
}
