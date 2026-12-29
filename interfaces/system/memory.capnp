@0xa4ad2e7ab3727f4e;
# Memory accounts (design/memory.md in sap-docs): who is charged for
# memory, apart from where it comes from. The memory manager holds the
# machine's RAM and backs every account from one pool; an account is
# charged for the chunks it holds, and its children's.
#
# Each account has a reservation, memory it is guaranteed, and a limit,
# what it may hold at most, counting its children's. Memory beyond the
# reservation comes from what nobody has reserved, while any is free;
# nothing is promised beyond the reservation (no overcommit). A child's
# reservation is carved from its parent's.
#
# An account has two capabilities: the account itself, to allocate from,
# and its control, kept by whoever made it, to empty it, end it or set its
# limit. Destroying what a program built is one `revoke` of its account.
#
# Calls follow the convention in `README.md`; the reply's label is a
# `Status`.
# TODO: mappings (the manager mapping frames into an address space it
# holds: lazy, pageable, swap, copy-on-write), pressure and trim
# (design/memory.md).

interface MemoryAccount {
  # A chunk of 2^sizeBits bytes of untyped memory (2^12 to 2^40), charged
  # to this account until released. `id` names it for `release`; `paddr`
  # is where it is, for DMA. Everything made from the chunk is destroyed
  # with it.
  # All of it is at physical addresses from `from` on and before `to`, for a
  # device that can't use others: anywhere, unless they are given.
  # TODO: a reservation is of bytes, wherever they are, so it doesn't
  # promise memory in a range; and who gives none may get what others need.
  # Once there is a machine whose devices don't reach all of its RAM.
  # Capabilities out: `untyped`.
  # Status: `badRequest` (size out of range), `overLimit` (this account or
  # one above it would exceed its limit), `outOfMemory` (no free chunk that
  # large in the range and outside others' reservations), `full` (the
  # manager's tables).
  allocate @0 (sizeBits :UInt8, from :UInt64, to :UInt64 = 0xffffffffffffffff) ->
      (id :UInt64, paddr :UInt64, untyped :Capability);

  # Give back chunk `id`: it and everything made from it are destroyed.
  # Status: `noSuchChunk` unless this account holds it.
  release @1 (id :UInt64) -> ();

  # A child account with `reservation` carved from this one's unreserved
  # part and `limit` at most this one's (and at least the reservation).
  # Capabilities out: `account`, `control`.
  # Status: `overLimit` (reservation or limit too large), `badRequest`
  # (limit below reservation), `full`.
  child @2 (reservation :UInt64, limit :UInt64) -> (account :MemoryAccount, control :AccountControl);

  # What the account holds, counting its children's, and its terms.
  usage @3 () -> (used :UInt64, reservation :UInt64, limit :UInt64);
}

interface AccountControl {
  # Empty the account: release its chunks, and end the children its holder
  # made, with everything under them. The account stays, with its
  # reservation, and so do the children made through this (`child`).
  revoke @0 () -> ();

  # Set the limit, at most the parent's and at least the reservation.
  # Below what the account holds, it can allocate nothing until it
  # releases enough; the account's holder isn't forced to.
  # Status: `badRequest` (below the reservation), `overLimit` (above the
  # parent's).
  setLimit @1 (limit :UInt64) -> ();

  # Revoke, then end the account: its reservation goes back to its parent
  # and its capabilities stop working. Children made through this move up to
  # its parent, which counted them already. The root account can't be ended.
  destroy @2 () -> ();

  # As `MemoryAccount.child`, but the child is this controller's, not the
  # account's holder's, who can't tell it is there but for what it uses. A
  # supervisor keeps memory this way that a component pays for and others
  # may still use once the component is gone.
  # Capabilities out: `account`, `control`.
  child @3 (reservation :UInt64, limit :UInt64) -> (account :MemoryAccount, control :AccountControl);
}

# What the machine's memory is used for: for whoever looks after the machine,
# not for components, which have their own account's `usage`.
interface MemoryStatus {
  # All of it is one of the three: `free`, `held` in chunks by accounts, or taken
  # by the memory manager's `records` of them.
  read @0 () -> (total :UInt64, free :UInt64, held :UInt64, records :UInt64);
}

enum Status {
  ok @0;
  badRequest @1;
  overLimit @2;
  outOfMemory @3;
  noSuchChunk @4;
  full @5;
}

# The badges of the root account's capabilities, which whoever starts the
# memory manager (the root task) mints from its endpoint. The root account
# has all the RAM as its reservation and limit.
const rootAccount :UInt64 = 2;
const rootControl :UInt64 = 3;
# The badge of a `MemoryStatus`, minted the same way.
const memoryStatus :UInt64 = 1;

# What an account costs the one it is a child of, in bytes: it counts as used
# there, as a chunk of that size would, until the account ends. It is what the
# manager's record of it takes. A chunk costs its size alone.
const accountCost :UInt64 = 256;
