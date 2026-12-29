//! Serving the interfaces of an account, `MemoryAccount` and its
//! `AccountControl`, and `MemoryStatus` (`interfaces/system/memory.capnp`):
//! reading each call's params, and writing its results.

use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::memory_capnp::Status;
use sap_interfaces::memory_capnp::account_control::set_limit_params;
use sap_interfaces::memory_capnp::memory_account::{
    allocate_params, allocate_results, child_params, release_params, usage_results,
};
use sap_interfaces::memory_capnp::memory_status::read_results;
use sap_interfaces::methods::{account_control, memory_account, memory_status};
use sap_interfaces::words;
use sap_rt::endpoint::Give;

use crate::accounts::Accounts;

/// What to answer a call: its results' length, and the capabilities.
type Answer = Result<(usize, Vec<Give>), Status>;

/// A call that has no results.
const DONE: Answer = Ok((0, Vec::new()));

/// Params that can't be read are a bad request.
fn malformed(_: capnp::Error) -> Status {
    Status::BadRequest
}

/// Serve a call with `label` and `words` on the capability to account
/// `index`, or, with `is_control`, on its control's. The results are written
/// to `out`.
pub fn serve(
    accounts: &mut Accounts,
    index: usize,
    is_control: bool,
    label: usize,
    words: &[u64],
    out: &mut [u64],
) -> Answer {
    match is_control {
        false => serve_account(accounts, index, label, words, out),
        true => serve_control(accounts, index, label, words),
    }
}

/// `MemoryAccount`.
fn serve_account(
    accounts: &mut Accounts,
    index: usize,
    label: usize,
    words: &[u64],
    out: &mut [u64],
) -> Answer {
    let segment = [words::bytes(words)];
    let reader = words::reader(&segment);
    match label {
        memory_account::ALLOCATE => {
            let params = reader
                .get_root::<allocate_params::Reader>()
                .map_err(malformed)?;
            let within = params.get_from()..params.get_to();
            let (block, id) = accounts.allocate(index, params.get_size_bits(), within)?;
            let copy = accounts.give([accounts.pool.slot(block)]);
            let copy = copy.inspect_err(|_| {
                let _ = accounts.release(index, id);
            })?;
            let length = encode::<allocate_results::Owned>(out, |mut results| {
                results.set_id(id);
                results.set_paddr(accounts.pool.paddr(block));
            });
            Ok((length, copy))
        }

        memory_account::RELEASE => {
            let params = reader
                .get_root::<release_params::Reader>()
                .map_err(malformed)?;
            accounts.release(index, params.get_id())?;
            DONE
        }

        memory_account::CHILD => {
            let params = reader
                .get_root::<child_params::Reader>()
                .map_err(malformed)?;
            make_child(accounts, index, params, false)
        }

        memory_account::USAGE => {
            let account = accounts.get(index).ok_or(Status::BadRequest)?;
            let length = encode::<usage_results::Owned>(out, |mut results| {
                results.set_used(account.used);
                results.set_reservation(account.reservation);
                results.set_limit(account.limit);
            });
            Ok((length, Vec::new()))
        }

        _ => Err(Status::BadRequest),
    }
}

/// `AccountControl`.
fn serve_control(accounts: &mut Accounts, index: usize, label: usize, words: &[u64]) -> Answer {
    let segment = [words::bytes(words)];
    let reader = words::reader(&segment);
    match label {
        account_control::REVOKE => {
            accounts.revoke(index);
            DONE
        }

        account_control::SET_LIMIT => {
            let params = reader
                .get_root::<set_limit_params::Reader>()
                .map_err(malformed)?;
            accounts.set_limit(index, params.get_limit())?;
            DONE
        }

        // The root account can't be ended.
        account_control::DESTROY if index != 0 => {
            accounts.end(index);
            DONE
        }

        // Its params are those of `MemoryAccount.child`.
        account_control::CHILD => {
            let params = reader
                .get_root::<child_params::Reader>()
                .map_err(malformed)?;
            make_child(accounts, index, params, true)
        }

        _ => Err(Status::BadRequest),
    }
}

/// Make a child of account `parent`, through its control if `is_controllers`,
/// and answer with the capabilities to it.
fn make_child(
    accounts: &mut Accounts,
    parent: usize,
    params: child_params::Reader,
    is_controllers: bool,
) -> Answer {
    let (reservation, limit) = (params.get_reservation(), params.get_limit());
    let child = accounts.child(parent, reservation, limit, is_controllers)?;
    let copies = accounts.give(accounts.capabilities(child));
    let copies = copies.inspect_err(|_| accounts.end(child))?;
    Ok((0, copies))
}

/// `MemoryStatus`: a call with `label` on the capability with the badge
/// `MEMORY_STATUS`.
pub fn serve_status(accounts: &Accounts, label: usize, out: &mut [u64]) -> Answer {
    if label != memory_status::READ {
        return Err(Status::BadRequest);
    }
    let books = accounts.books();
    let length = encode::<read_results::Owned>(out, |mut results| {
        results.set_total(books.total);
        results.set_free(books.free);
        results.set_held(books.held);
        results.set_records(books.records);
    });
    Ok((length, Vec::new()))
}

/// Build a message with `build` into `out`; the number of words.
fn encode<T: capnp::traits::Owned>(out: &mut [u64], build: impl FnOnce(T::Builder<'_>)) -> usize {
    let mut scratch = [0u8; 256];
    let mut allocator = SingleSegmentAllocator::new(&mut scratch);
    let mut message = Builder::new(&mut allocator);
    build(message.init_root::<T::Builder<'_>>());
    words::pack(&message, out).expect("memory: a reply too large")
}
