//! Calls on memory accounts and the memory manager's `MemoryStatus`
//! (`interfaces/system/memory.capnp`), laid out as `interfaces/README.md`
//! describes. Messages are built on the stack: nothing here allocates, since the
//! heap grows through an account.

use core::ops::Range;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::memory_capnp::account_control::set_limit_params;
use sap_interfaces::memory_capnp::memory_account::{
    allocate_params, allocate_results, child_params, release_params, usage_results,
};
use sap_interfaces::memory_capnp::memory_status::read_results;
use sap_interfaces::{methods, words};
use sap_sys::cnode::SlotRef;
use sap_sys::endpoint;

use crate::slots::slot;

pub use sap_interfaces::memory_capnp::{ACCOUNT_COST, Status};

/// Why a call on an account failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The memory manager refused it.
    Refused(Status),
    /// The call didn't reach the memory manager: the kernel answered, for
    /// an empty slot or a capability that isn't an account's.
    /// TODO: the kernel answers a call on a non-endpoint with its error
    /// code as the label, which a server's labels can't be told apart
    /// from; codes 1 to 5 read as a `Status` (design/kernel.md in
    /// sap-docs).
    Call(sap_sys::sys::Error),
    /// The reply wasn't what the interface says.
    BadReply,
}

/// A chunk `allocate` gave.
#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    /// Its name, for `release`.
    pub id: u64,
    pub paddr: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub reservation: u64,
    pub limit: u64,
}

/// What the machine's memory is used for (`MemoryStatus`), in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineMemory {
    pub total: u64,
    pub free: u64,
    pub held: u64,
    pub records: u64,
}

/// Room for any of these calls' params or results.
const WORDS: usize = 8;

/// The message `build` builds, as the words of a call, and their number.
fn message<T: capnp::traits::Owned>(build: impl FnOnce(T::Builder<'_>)) -> ([u64; WORDS], usize) {
    let mut scratch = [0u64; WORDS];
    // SAFETY: any bytes are valid `u8`s, and the slice covers exactly the
    // scratch words, which it borrows.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(scratch.as_mut_ptr().cast::<u8>(), WORDS * 8) };
    let mut allocator = SingleSegmentAllocator::new(bytes);
    let mut message = Builder::new(&mut allocator);
    build(message.init_root::<T::Builder<'_>>());
    let mut out = [0; WORDS];
    let n = words::pack(&message, &mut out).expect("account: a message too large for its buffer");
    (out, n)
}

/// Call `cap` with `label` and `words`; the reply's words. It must come with
/// as many capabilities as `receive` says, which go into the slots from the one
/// it names. The thread's receive window is put back afterwards.
fn call(
    cap: usize,
    label: usize,
    words: &[u64],
    receive: (SlotRef, usize),
) -> Result<([u64; WORDS], usize), Error> {
    let (first, capabilities) = receive;
    let (programs, count) = endpoint::receive_window();
    endpoint::set_receive_window(first, capabilities);
    let mut out = [0; WORDS];
    let reply = endpoint::call(cap, label, words, &[], &mut out);
    endpoint::set_receive_window(programs, count);
    let reply = reply.map_err(Error::Call)?;
    match reply.info.label() {
        0 if reply.info.extra_caps() == capabilities => Ok((out, reply.info.length().min(WORDS))),
        0 => Err(Error::BadReply),
        label => match u16::try_from(label)
            .ok()
            .and_then(|l| Status::try_from(l).ok())
        {
            Some(status) => Err(Error::Refused(status)),
            None => Err(Error::Call(sap_sys::sys::Error(label))),
        },
    }
}

/// For a call whose reply brings no capabilities.
const NONE: (SlotRef, usize) = (slot(0), 0);

/// A chunk of 2^`size_bits` bytes from `account`, into `slot`.
pub fn allocate(account: usize, size_bits: u8, slot: SlotRef) -> Result<Chunk, Error> {
    allocate_within(account, size_bits, 0..u64::MAX, slot)
}

/// `allocate`, with all of the chunk at physical addresses in `within`.
pub fn allocate_within(
    account: usize,
    size_bits: u8,
    within: Range<u64>,
    slot: SlotRef,
) -> Result<Chunk, Error> {
    let (params, n) = message::<allocate_params::Owned>(|mut p| {
        p.set_size_bits(size_bits);
        p.set_from(within.start);
        p.set_to(within.end);
    });
    let (out, len) = call(
        account,
        methods::memory_account::ALLOCATE,
        &params[..n],
        (slot, 1),
    )?;
    let segment = [words::bytes(&out[..len])];
    let reader = words::reader(&segment);
    let results = reader
        .get_root::<allocate_results::Reader>()
        .map_err(|_| Error::BadReply)?;
    Ok(Chunk {
        id: results.get_id(),
        paddr: results.get_paddr(),
    })
}

/// Give chunk `id` back to `account`.
pub fn release(account: usize, id: u64) -> Result<(), Error> {
    let (params, n) = message::<release_params::Owned>(|mut p| p.set_id(id));
    call(
        account,
        methods::memory_account::RELEASE,
        &params[..n],
        NONE,
    )
    .map(drop)
}

/// A child of `account` with `reservation` and `limit`: its own capability into
/// the slot `first`, its control's into the one after it.
pub fn child(account: usize, reservation: u64, limit: u64, first: SlotRef) -> Result<(), Error> {
    let (params, n) = message::<child_params::Owned>(|mut p| {
        p.set_reservation(reservation);
        p.set_limit(limit);
    });
    call(
        account,
        methods::memory_account::CHILD,
        &params[..n],
        (first, 2),
    )
    .map(drop)
}

/// A child of the account `control` controls, as `child`, but the
/// controller's: it outlives that account being emptied or ended.
pub fn child_by_control(
    control: usize,
    reservation: u64,
    limit: u64,
    first: SlotRef,
) -> Result<(), Error> {
    // The method's params are those of `MemoryAccount.child`.
    let (params, n) = message::<child_params::Owned>(|mut p| {
        p.set_reservation(reservation);
        p.set_limit(limit);
    });
    let window = (first, 2);
    call(
        control,
        methods::account_control::CHILD,
        &params[..n],
        window,
    )
    .map(drop)
}

/// What `account` holds, counting its children's, and its terms.
pub fn usage(account: usize) -> Result<Usage, Error> {
    let (out, len) = call(account, methods::memory_account::USAGE, &[], NONE)?;
    let segment = [words::bytes(&out[..len])];
    let reader = words::reader(&segment);
    let results = reader
        .get_root::<usage_results::Reader>()
        .map_err(|_| Error::BadReply)?;
    Ok(Usage {
        used: results.get_used(),
        reservation: results.get_reservation(),
        limit: results.get_limit(),
    })
}

/// What the machine's memory is used for, from the `MemoryStatus` at `status`.
pub fn machine_memory(status: usize) -> Result<MachineMemory, Error> {
    let (out, len) = call(status, methods::memory_status::READ, &[], NONE)?;
    let segment = [words::bytes(&out[..len])];
    let reader = words::reader(&segment);
    let results = reader
        .get_root::<read_results::Reader>()
        .map_err(|_| Error::BadReply)?;
    Ok(MachineMemory {
        total: results.get_total(),
        free: results.get_free(),
        held: results.get_held(),
        records: results.get_records(),
    })
}

/// Release every chunk of the account `control` controls, and end the
/// children its holder made.
pub fn revoke(control: usize) -> Result<(), Error> {
    call(control, methods::account_control::REVOKE, &[], NONE).map(drop)
}

/// Set the limit of the account `control` controls.
pub fn set_limit(control: usize, limit: u64) -> Result<(), Error> {
    let (params, n) = message::<set_limit_params::Owned>(|mut p| p.set_limit(limit));
    call(
        control,
        methods::account_control::SET_LIMIT,
        &params[..n],
        NONE,
    )
    .map(drop)
}

/// Revoke the account `control` controls, then end it.
pub fn destroy(control: usize) -> Result<(), Error> {
    call(control, methods::account_control::DESTROY, &[], NONE).map(drop)
}
