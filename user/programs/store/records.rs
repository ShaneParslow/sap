//! The graph as the records of a volume (`sap_volume`), one for each lasting ref and
//! account, by its number. This is a part of the format on the disk: what is here
//! can only be added to.
//!
//! A record's head starts with what it is:
//!
//! | kind      | then                                                          |
//! |-----------|---------------------------------------------------------------|
//! | `ACCOUNT` | the account above it (0 for the top one), its root, its limit |
//! | `EMPTY`   | the account it belongs to: a ref never written                |
//! | `REF`     | its account, the type and the hash (4) of its value, and for  |
//! |           | each capability in it, its word and the badge of the object   |
//! |           | it is to (`object`)                                           |
//!
//! The body of a `REF` is the value's words. What accounts use isn't there: it
//! follows from the rest.
//!
//! TODO: capabilities to objects of other volumes, with the volume's identity.

use alloc::vec::Vec;

use sap_interfaces::store_capnp::{ACCOUNT_COST, REF_COST};
use sap_rpc::MAX_CAPABILITIES;
use sap_volume::{Error, MAX_HEAD, Records};

use crate::graph::Graph;
use crate::object::{Object, TEMPORARY};
use crate::value::{Hash, Link, Value};

const ACCOUNT: u64 = 1;
const EMPTY: u64 = 2;
const REF: u64 = 3;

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
            head.extend([
                ACCOUNT,
                account.parent.unwrap_or(0),
                account.root,
                account.limit,
            ]);
            return Some((number, &[]));
        }

        let (&number, holder) = holder?;
        let Some(value) = &holder.value else {
            head.extend([EMPTY, holder.account]);
            return Some((number, &[]));
        };
        head.extend([REF, holder.account, value.type_id]);
        let hash = value.hash.as_chunks().0.iter();
        head.extend(hash.map(|&bytes| u64::from_le_bytes(bytes)));
        for link in &value.links {
            head.extend([link.word as u64, link.to.badge() as u64]);
        }
        Some((number, &value.words))
    }
}

/// Add the record `number` to `graph`, which has all those with lower numbers. An
/// account's number is lower than those of what is in it.
pub fn add(graph: &mut Graph, number: u64, head: &[u64], body: &[u64]) -> Result<(), Error> {
    if number == 0 || number >= graph.next {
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
            graph.put_account(number, parent, root, limit);
            Ok(())
        }

        [EMPTY, account] => add_ref(graph, number, account, None),

        [REF, account, type_id, a, b, c, d, ref links @ ..] => {
            let mut hash = Hash::default();
            for (bytes, word) in hash.as_chunks_mut().0.iter_mut().zip([a, b, c, d]) {
                *bytes = word.to_le_bytes();
            }
            if links.len() > 2 * MAX_CAPABILITIES {
                return Err(Error::Damaged);
            }
            let links = links.as_chunks().0.iter().map(|&[word, badge]| {
                let to = Object::from_badge(badge as usize).ok_or(Error::Damaged)?;
                let word = word as usize;
                let is_valid = word < body.len() && !to.is_temporary();
                is_valid.then_some(Link { word, to }).ok_or(Error::Damaged)
            });
            let links: Vec<Link> = links.collect::<Result<_, _>>()?;
            let value = Value {
                hash,
                type_id,
                words: body.into(),
                links: links.into(),
            };
            add_ref(graph, number, account, Some(value))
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
/// account, and that each account has its root.
pub fn check(graph: &Graph) -> Result<(), Error> {
    let has_root = |(number, account): (&u64, &crate::graph::Account)| {
        let root = graph.refs.get(&account.root);
        root.is_some_and(|root| root.account == *number)
    };
    let is_whole = graph.accounts.contains_key(&graph.top()) && graph.accounts.iter().all(has_root);
    is_whole.then_some(()).ok_or(Error::Damaged)
}
