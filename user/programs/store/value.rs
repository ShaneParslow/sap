//! Values, as the store keeps them: the words of a struct whose type it doesn't
//! know (`sap_rpc::Request::opaque`), and the objects that the capabilities in
//! it are to.

use alloc::boxed::Box;

use sap_interfaces::store_capnp::CAPABILITY_COST;
use sap_ring::as_bytes;
use sap_rpc::{CAPABILITY_WORDS, MAX_CAPABILITIES};

use crate::object::Object;

/// The words of `Ref.read`'s results besides the value: the struct and the hash.
const RESULTS_WORDS: usize = 3 + size_of::<Hash>() / size_of::<u64>();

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

/// The words that a value with `links` capabilities may take for `Ref.read` to
/// give it in results of `room` words; none if not even the capabilities fit.
pub fn longest(room: usize, links: usize) -> Option<usize> {
    debug_assert!(links <= MAX_CAPABILITIES);
    let table = match links {
        0 => 0,
        links => CAPABILITY_WORDS * links + 1,
    };
    room.checked_sub(RESULTS_WORDS + table)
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
    // All at once, which is several times as fast as word by word. They are in a
    // message's byte order already.
    hasher.update(as_bytes(words));
    *hasher.finalize().as_bytes()
}
