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
# Any number of them run at the same time, each entry's program once at most.

using End = import "supervisor.capnp".End;

interface Launcher {
  # A new entry, whose program may store up to `storage` bytes, and up to
  # `temporary` for the time of a run. `settings` are the program's, as a request to the
  # resolver has them (`Wanted.settings`); empty for none. Fails if there is an entry
  # with this name. Whether there is such a program, with such settings, and as much
  # temporary storage, shows when it is run.
  add @0 (name :Text, program :Text, storage :UInt64, temporary :UInt64, settings :Data)
      -> ();

  # Start the entry's program unless it runs already, and wait until it ends: how it
  # did.
  run @1 (name :Text) -> (end :End);

  # Remove the entry, and all its program stored. Fails while that runs.
  remove @2 (name :Text) -> ();

  # What the entry's program stores in its state, and how much it may, in bytes.
  usage @3 (name :Text) -> (used :UInt64, limit :UInt64);

  # Start the entry's program unless it runs already, and have it run until it ends by
  # itself or is stopped: if the launcher ends before that, as when the machine is
  # turned off, the next one with its state starts the program again. A launcher that is
  # asked to finish (`Component.finishes`) has its programs finish first.
  start @4 (name :Text) -> ();

  # Stop the entry's program, whatever it does: once this is answered, it doesn't run.
  # Does nothing if it didn't.
  stop @5 (name :Text) -> ();

  # The entries, the last one added first: those before the one named `after`, or from
  # the last on if that is empty. As many as fit an answer; `isAll` if there are no more.
  list @6 (after :Text) -> (entries :List(EntryStatus), isAll :Bool);

  # Have the entry's program end in good order (`Instance.finish` in `supervisor.capnp`):
  # once this is answered, it doesn't run. That may take as long as the program wants;
  # `stop` ends it meanwhile. Does nothing if it didn't run.
  finish @7 (name :Text) -> ();
}

struct EntryStatus {
  name @0 :Text;
  program @1 :Text;
  isRunning @2 :Bool;
}
