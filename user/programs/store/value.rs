//! Values, as the store keeps them: the words of a struct whose type it doesn't
//! know (`sap_rpc::Request::opaque`), and the objects that the capabilities in
//! it are to.

use alloc::boxed::Box;

use sap_interfaces::store_capnp::CAPABILITY_COST;
use sap_rpc::{CAPABILITY_WORDS, MAX_CAPABILITIES, RETURN_WORDS};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;

use crate::object::Object;

/// The words of `Ref.read`'s results besides the value: the struct and the hash.
const RESULTS_WORDS: usize = 3 + size_of::<Hash>() / size_of::<u64>();

/// The words that a value and its capabilities may take, for the results of
/// `Ref.read` to fit a message, and those the capabilities take of them.
pub const MAX_WORDS: usize = MAX_MESSAGE_LENGTH - RETURN_WORDS - RESULTS_WORDS;

pub type Hash = [u8; 32];

/// A capability in a value: the word it goes in, and what it is to.
#[derive(Clone, Copy)]
pub struct Link {
    pub word: usize,
    pub to: Object,
}

/// An immutable struct, with its type.
pub struct Value {
    pub hash: Hash,
    /// The id its writer gave as its type's.
    pub type_id: u64,
    pub words: Box<[u64]>,
    pub links: Box<[Link]>,
}

impl Value {
    pub fn new(type_id: u64, words: &[u64], links: &[Link]) -> Self {
        Value {
            hash: hash(type_id, words, links),
            type_id,
            words: words.into(),
            links: links.into(),
        }
    }

    /// What it costs the account of the ref that holds it.
    pub fn cost(&self) -> u64 {
        size_of_val(&*self.words) as u64 + self.links.len() as u64 * CAPABILITY_COST
    }
}

/// Whether a value of `words` words with `links` capabilities can be read again.
pub fn fits(words: usize, links: usize) -> bool {
    debug_assert!(links <= MAX_CAPABILITIES);
    let table = match links {
        0 => 0,
        links => CAPABILITY_WORDS * links + 1,
    };
    words + table <= MAX_WORDS
}

/// The hash that names a value: of its type, its words, which are the same for
/// equal values, and what its capabilities are to.
fn hash(type_id: u64, words: &[u64], links: &[Link]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    let mut add = |word: u64| {
        hasher.update(&word.to_le_bytes());
    };
    add(type_id);
    add(links.len() as u64);
    for link in links {
        add(link.word as u64);
        add(link.to.badge() as u64);
    }
    for &word in words {
        // In a message's byte order already.
        add(u64::from_le(word));
    }
    *hasher.finalize().as_bytes()
}
