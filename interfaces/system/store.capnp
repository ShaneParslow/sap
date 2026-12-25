@0xb8c11c00d8fdabde;
# The store: where programs keep state that outlives them, held in values,
# refs and storage accounts (design/store.md in sap-docs).
#
# A value is an immutable Cap'n Proto struct of a type of the program's own.
# A ref holds one value, and can be set to another. Holding the capability to
# a ref or an account is the permission to use it: there are no names, and no
# way to ask for a value by its hash.
#
# The capabilities in a value may be to refs, blobs, storage accounts and their
# controls, of the same store; it refuses a value with any other. They link
# the values into a graph.
#
# Every ref belongs to a storage account, which pays for it and its value, and
# lives as long as that account keeps it. A capability to it from elsewhere,
# even one in a value of another account, doesn't keep it: calls on one that
# is gone fail, and in a value read it is left out.
#
# An account is *lasting* or *temporary*, and so are the refs and accounts made
# with it. Both work the same, so a program can put the same values in either, but
# what is temporary is never saved: it goes with the store at the latest. A lasting
# ref refuses a value with a capability to anything temporary, which would lead
# nowhere later. The other way round is fine.
#
# What the store exports are the two accounts that all others are under, one of
# each kind, with the store's own limits. Unlike the capabilities the store gives
# itself, one to an export can't be in a value.
#
# A *blob* (`blob.capnp`) is for bytes, any number of them: a file, a program's image. It
# belongs to an account as a ref does, is written once, from the start to the end, and
# never changes after that.
#
# A value can be as long as the answer to `read` with it: about 800 bytes by the
# kernel's calls, and 8000 on a channel, which any capability to the store
# opens. A program with the first only can't read one that needs the second.
#
# A store keeps what is lasting on a disk, or, if it has none, in memory, where that
# goes with the store too. What is on the disk is always as it was at one moment, for
# all accounts together: if the store or the power fails, they are as of the last
# time the store saved. That is when somebody asks (`save`), and within about a
# second of any change.
#
# TODO: blobs mapped, not copied, and not all in the store's memory; subscribing; writing
# several refs at once; taking back one capability given out.

using Blob = import "blob.capnp".Blob;

interface Ref {
  # The value: its hash, the id of its type, and itself. A ref that was never
  # written has no hash and no value.
  read @0 () -> (hash :Data, type :UInt64, value :AnyPointer);

  # Make `value`, a struct, the ref's value, if the one it has is still the
  # one with the hash `expected` (empty for none). `written` says whether it
  # was, and `hash` is that of the value it has now.
  write @1 (expected :Data, type :UInt64, value :AnyPointer)
      -> (written :Bool, hash :Data);

  # The same ref, without `write`. Capabilities in its value are given as
  # they were saved.
  readOnly @2 () -> (ref :Ref);

  # Return once everything lasting written to the store so far, by anybody, is
  # saved. `isSaved` says whether that is so for this ref: not if it is temporary,
  # or if the store has no disk. If it fails, everything is still there, but may be
  # lost with the store.
  save @3 () -> (isSaved :Bool);
}

interface StorageAccount {
  # The account's root, the ref its holder starts from: there as long as the
  # account is.
  root @0 () -> (ref :Ref);

  # A new ref of this account's.
  create @1 () -> (ref :Ref);

  # What the account pays for, its children's included, and the most it may,
  # in bytes.
  usage @2 () -> (used :UInt64, limit :UInt64);

  # A new account that this one pays for, with a limit of its own up to this
  # one's.
  child @3 (limit :UInt64) -> (account :StorageAccount, control :StorageControl);

  # Free what can't be reached from the root through the account's own refs:
  # its other refs, its blobs, and the accounts it made. That includes what was made and
  # isn't linked yet, so whoever uses an account does this between changes, and
  # whoever started a program with it, once the program has ended.
  collect @4 () -> ();

  # As a ref's.
  save @5 () -> (isSaved :Bool);

  # A new blob of this account's, which is to have `size` bytes. The account pays for all
  # of them from now on.
  createBlob @6 (size :UInt64) -> (writer :BlobWriter);
}

# For whoever makes a blob, until it is finished. One that isn't is never saved, and is
# freed by `collect`, as nothing leads to it.
interface BlobWriter {
  # The next bytes. Fails, and adds none, if they are more than the blob is to have.
  write @0 (data :Data) -> ();

  # The blob has all its bytes, and is only for reading from now on: a capability to it,
  # and its BLAKE3 hash. Fails if it doesn't have them all. Again, it is the same blob.
  finish @1 () -> (blob :Blob, hash :Data);
}

# For whoever made an account, not whoever uses it.
interface StorageControl {
  # End the account: free all of it, and the accounts under it.
  end @0 () -> ();
}

# What the store charges an account for, besides the words of values: each ref
# it has other than the root, each capability in a value, and each account
# under it, with its root.
const refCost :UInt64 = 320;
const capabilityCost :UInt64 = 24;
const accountCost :UInt64 = 768;
# A blob, besides its bytes, which are counted as whole blocks of 4 KiB.
const blobCost :UInt64 = 512;
