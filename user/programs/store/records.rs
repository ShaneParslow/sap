//! The graph as the records of a volume (`sap_volume`), one for each lasting ref and
//! account, and for each finished blob and piece of one, by its number. This is a part of
//! the format on the disk: what is here can only be added to.
//!
//! A record's head starts with what it is:
//!
//! | kind      | then                                                          |
//! |-----------|---------------------------------------------------------------|
//! | `ACCOUNT` | the account above it (0 for the top one), its root, its limit |
//! |           | and, if it is a part of the top one, which (`Graph::part`)    |
//! | `EMPTY`   | the account it belongs to: a ref never written                |
//! | `REF`     | its account, the type and the hash (4) of its value, and for  |
//! |           | each capability in it, its word and the badge of the object   |
//! |           | it is to (`object`)                                           |
//! | `BLOB`    | its account, its size in bytes, their hash (4)                |
//! | `PIECE`   | the blob it is of: the numbers right after that one's are     |
//! |           | those of its pieces (`blob`), in order                        |
//!
//! The body of a `REF` is the value's words, that of a `PIECE` its bytes, with zeros up to
//! a whole word. What accounts use isn't there: it follows from the rest.
//!
//! TODO: capabilities to objects of other volumes, with the volume's identity.

use alloc::vec::Vec;

use sap_interfaces::store_capnp::{ACCOUNT_COST, REF_COST};
use sap_rpc::MAX_CAPABILITIES;
use sap_volume::{Error, MAX_HEAD, Records};

use crate::blob::{self, Blob};
use crate::graph::Graph;
use crate::object::{self, Object, TEMPORARY};
use crate::value::{Hash, Link, Value};

const ACCOUNT: u64 = 1;
const EMPTY: u64 = 2;
const REF: u64 = 3;
const BLOB: u64 = 4;
const PIECE: u64 = 5;

const _: () = assert!(3 + size_of::<Hash>() / 8 + 2 * MAX_CAPABILITIES <= MAX_HEAD);

impl Records for Graph {
    fn next(&self, from: u64, head: &mut Vec<u64>) -> Option<(u64, &[u64])> {
        let lasting = from..TEMPORARY.max(from);
        let account = self.accounts.range(lasting.clone()).next();
        let holder = self.refs.range(lasting).next();
        // Refs and accounts share one count of numbers.
        let is_account = match (account, holder) {
            (Some((account, _)), Some((holder, _))) => account < holder,
            (account, _) => account.is_some(),
        };
        if is_account {
            let (&number, account) = account?;
            let parent = account.parent.unwrap_or(0);
            head.extend([ACCOUNT, parent, account.root, account.own_limit()]);
            if account.part != 0 {
                head.push(account.part.into());
            }
            return Some((number, &[]));
        }

        // Then the blobs, all of whose numbers are higher.
        let Some((&number, holder)) = holder else {
            return next_of_blobs(self, from, head);
        };
        let Some(value) = &holder.value else {
            head.extend([EMPTY, holder.account]);
            return Some((number, &[]));
        };
        head.extend([REF, holder.account, value.type_id]);
        head.extend(hash_words(&value.hash));
        for link in &value.links {
            head.extend([link.word as u64, link.to.badge()]);
        }
        Some((number, &value.words))
    }
}

/// `Records::next` for the blobs of `graph` that are finished, and their pieces.
fn next_of_blobs<'a>(graph: &'a Graph, from: u64, head: &mut Vec<u64>) -> Option<(u64, &'a [u64])> {
    let from = from.max(object::BLOB);
    let lasting = object::BLOB | TEMPORARY;

    // A piece of the last one that starts before, if it has as many.
    if let Some((&number, blob)) = graph.blobs.range(..from).next_back()
        && blob.is_finished()
        && let Some(piece) = blob.pieces.get((from - number - 1) as usize)
    {
        head.extend([PIECE, number]);
        return Some((from, piece));
    }

    let mut blobs = graph.blobs.range(from..lasting.max(from));
    let (&number, blob) = blobs.find(|(_, blob)| blob.is_finished())?;
    head.extend([BLOB, blob.account, blob.size]);
    head.extend(hash_words(&blob.hash));
    Some((number, &[]))
}

fn hash_words(hash: &Hash) -> impl Iterator<Item = u64> {
    let words = hash.as_chunks().0.iter();
    words.map(|&bytes| u64::from_le_bytes(bytes))
}

fn hash_from(words: [u64; 4]) -> Hash {
    let mut hash = Hash::default();
    for (bytes, word) in hash.as_chunks_mut().0.iter_mut().zip(words) {
        *bytes = word.to_le_bytes();
    }
    hash
}

/// Add the record `number` to `graph`, which has all those with lower numbers. An
/// account's number is lower than those of what is in it.
pub fn add(graph: &mut Graph, number: u64, head: &[u64], body: &[u64]) -> Result<(), Error> {
    let count = number & !object::BLOB;
    if count == 0 || count >= graph.next {
        return Err(Error::Damaged);
    }
    let is_blobs = matches!(head.first(), Some(&(BLOB | PIECE)));
    if is_blobs != (number != count) {
        return Err(Error::Damaged);
    }
    match *head {
        [ACCOUNT, parent, root, limit] => {
            let is_top = number == graph.top();
            if is_top != (parent == 0) {
                return Err(Error::Damaged);
            }
            let parent = (!is_top).then_some(parent);
            if let Some(parent) = parent {
                charge(graph, parent, ACCOUNT_COST)?;
            }
            graph.put_account(number, parent, root, limit, 0);
            Ok(())
        }

        [ACCOUNT, top, root, limit, part] => {
            let part = u16::try_from(part).map_err(|_| Error::Damaged)?;
            if part == 0 || top != graph.top() || graph.has_part(top, part) {
                return Err(Error::Damaged);
            }
            charge(graph, top, ACCOUNT_COST)?;
            graph.put_account(number, Some(top), root, limit, part);
            Ok(())
        }

        [EMPTY, account] => add_ref(graph, number, account, None),

        [REF, account, type_id, a, b, c, d, ref links @ ..] => {
            if links.len() > 2 * MAX_CAPABILITIES {
                return Err(Error::Damaged);
            }
            let links = links.as_chunks().0.iter().map(|&[word, badge]| {
                let to = Object::from_badge(badge).ok_or(Error::Damaged)?;
                let word = word as usize;
                let is_writer = matches!(to, Object::BlobWriter(_));
                let is_valid = word < body.len() && !to.is_temporary() && !is_writer;
                is_valid.then_some(Link { word, to }).ok_or(Error::Damaged)
            });
            let links: Vec<Link> = links.collect::<Result<_, _>>()?;
            let value = Value {
                hash: hash_from([a, b, c, d]),
                type_id,
                words: body.into(),
                links: links.into(),
            };
            add_ref(graph, number, account, Some(value))
        }

        [BLOB, account, size, a, b, c, d] => {
            let cost = blob::cost(size).ok_or(Error::Damaged)?;
            charge(graph, account, cost)?;
            let blob = Blob::finished(account, size, hash_from([a, b, c, d]));
            graph.put_blob(number, blob);
            Ok(())
        }

        [PIECE, number_of_blob] => {
            let blob = graph.blobs.get_mut(&number_of_blob);
            let blob = blob.ok_or(Error::Damaged)?;
            let index = blob.pieces.len();
            let is_next = number == number_of_blob + 1 + index as u64;
            if !is_next || body.is_empty() || body.len() != blob.piece_words(index) {
                return Err(Error::Damaged);
            }
            blob.pieces.push(body.into());
            Ok(())
        }

        _ => Err(Error::Damaged),
    }
}

fn add_ref(
    graph: &mut Graph,
    number: u64,
    account: u64,
    value: Option<Value>,
) -> Result<(), Error> {
    let holder = graph.accounts.get(&account).ok_or(Error::Damaged)?;
    let cost = if holder.root == number { 0 } else { REF_COST };
    charge(graph, account, cost + value.as_ref().map_or(0, Value::cost))?;
    graph.put_ref(number, account, value);
    Ok(())
}

/// Count `bytes` on `account`, which has to be there and may use them.
fn charge(graph: &mut Graph, account: u64, bytes: u64) -> Result<(), Error> {
    graph.charge(account, bytes).map_err(|_| Error::Damaged)
}

/// Check what can only be seen with every record there: that there is a top
/// account, and that each account has its root, and each blob all its pieces.
pub fn check(graph: &Graph) -> Result<(), Error> {
    let has_root = |(number, account): (&u64, &crate::graph::Account)| {
        let root = graph.refs.get(&account.root);
        root.is_some_and(|root| root.account == *number)
    };
    let has_pieces = |blob: &Blob| blob.pieces.len() as u64 == blob::count_pieces(blob.size);
    let is_whole = graph.accounts.contains_key(&graph.top())
        && graph.accounts.iter().all(has_root)
        && graph.blobs.values().all(has_pieces);
    is_whole.then_some(()).ok_or(Error::Damaged)
}
