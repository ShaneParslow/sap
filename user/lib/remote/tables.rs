//! What this end of a connection remembers for the other: the objects it may call, by
//! number, and the answers to its questions until it says that it is done with them.
//!
//! A number that isn't in the tables ends the connection, as the two ends then disagree
//! on what was said.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use sap_message::Exception;

use crate::{Error, Value};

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

/// An answer that was sent.
pub enum Answer<Object> {
    /// The results, for calls on what is in them, and the numbers their capabilities
    /// were given.
    Results {
        value: Value<Object>,
        exports: Vec<u32>,
    },
    Failed(Exception),
}

/// The answers the other machine may still use, by the numbers of its questions.
pub struct Answers<Object>(BTreeMap<u32, Answer<Object>>);

impl<Object> Answers<Object> {
    pub fn new() -> Self {
        Answers(BTreeMap::new())
    }

    /// Check that `question` is a number that isn't in use.
    pub fn check_new(&self, question: u32) -> Result<(), Error> {
        match self.0.contains_key(&question) {
            true => Err(Error::Malformed("a question with a number in use")),
            false => Ok(()),
        }
    }

    pub fn add(&mut self, question: u32, answer: Answer<Object>) {
        self.0.insert(question, answer);
    }

    pub fn get(&self, question: u32) -> Result<&Answer<Object>, Error> {
        let answer = self.0.get(&question);
        answer.ok_or(Error::Malformed("no question has that number"))
    }

    pub fn remove(&mut self, question: u32) -> Result<Answer<Object>, Error> {
        let answer = self.0.remove(&question);
        answer.ok_or(Error::Malformed("no question has that number"))
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.0.len()
    }
}
