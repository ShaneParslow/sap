@0xc93df3e7aa338590;
# The launcher: keeps launch entries, each a program and its state, and starts
# the programs from them (design/store.md in sap-docs). An entry's state is a
# lasting storage account (`store.capnp`) that is the entry's own: a program stopped
# and started again from the same entry finds what it kept, and two entries of one
# program have nothing in common.
#
# The program gets it as its argument `state`. If it declares an argument
# `temporary`, it also gets a temporary account, a new one for each run, which ends
# with that.
#
# TODO: programs that run while the launcher does something else, several at
# once, and stopping one: `run` answers when the program has ended, and a server
# can't answer a call later yet.

using End = import "supervisor.capnp".End;

interface Launcher {
  # A new entry, whose program may store up to `storage` bytes, and up to
  # `temporary` for the time of a run. Fails if there is one with this name.
  # Whether there is such a program, and as much temporary storage, shows when it
  # is run.
  add @0 (name :Text, program :Text, storage :UInt64, temporary :UInt64) -> ();

  # Run the entry's program until it ends: how it did.
  run @1 (name :Text) -> (end :End);

  # Remove the entry, and all its program stored.
  remove @2 (name :Text) -> ();

  # What the entry's program stores in its state, and how much it may, in bytes.
  usage @3 (name :Text) -> (used :UInt64, limit :UInt64);
}
