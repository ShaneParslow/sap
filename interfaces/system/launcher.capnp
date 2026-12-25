@0xc93df3e7aa338590;
# The launcher: keeps launch entries, each a program and its state, and starts
# the programs from them (design/store.md in sap-docs). An entry's state is a
# lasting storage account (`store.capnp`) that is the entry's own: a program stopped
# and started again from the same entry finds what it kept, and two entries of one
# program have nothing in common.
#
# The program gets it as its argument `state`, if it declares one. If it declares an
# argument `temporary`, it also gets a temporary account, a new one for each run, which
# ends with that.
#
# Any number of them run at the same time, each entry's program once at most.
#
# The programs are those that came with the machine's boot image, and those that were
# *installed*: the launcher keeps those itself, in its own state. An entry has one
# particular program, whatever is installed later, also with the same name.
# TODO: programs of the boot image are known by name only, so another image may have others
# with the same names.
#
# What a program imports is served by the installed programs that its entry *uses*, then by
# what is there for all of them, the launcher's own log, and then by programs of the boot
# image. All but the log run for this program alone, and end with it.

using BlobWriter = import "store.capnp".BlobWriter;
using End = import "supervisor.capnp".End;

interface Launcher {
  # A new entry for `program`, which may store up to `storage` bytes, and up to
  # `temporary` for the time of a run. `settings` are the program's, as a request to the
  # resolver has them (`Wanted.settings`); empty for none. Fails if there is an entry
  # with this name, or no such program installed. Whether the boot image has it, with such
  # settings, and there is as much temporary storage, shows when it is run.
  #
  # `uses` are the hashes of other installed programs that serve what the program imports,
  # or what they import themselves; the entry has them as it has its own program. They are
  # started only if something imports what they serve, and get no state. Fails if two of
  # all these programs have the same name.
  add @0 (name :Text, program :Program, storage :UInt64, temporary :UInt64, settings :Data,
          uses :List(Data)) -> ();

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

  # Keep the program with `manifest`, the message of a `Manifest` (`component.capnp`), whose
  # image has `imageSize` bytes: its hash, the manifest's.
  # Whoever installs it writes the image to `image`, and then calls `completeInstall`:
  # there is no such program until then, and none after all if the launcher ends before.
  # Installing it again meanwhile starts over. If it was installed already, there is no
  # `image`, and nothing to do.
  install @8 (manifest :Data, imageSize :UInt64) -> (program :Data, image :BlobWriter);

  # All of the image is written: the program is installed, and saved. Fails if there are
  # bytes missing, or the image isn't the one that the manifest is for; then it has to be
  # installed from the start.
  completeInstall @9 (program :Data) -> ();

  # Don't keep an installed program any more, or one that is being installed. Entries that
  # have it keep it for themselves.
  uninstall @10 (program :Data) -> ();

  # The programs that are installed, the last one first, as `list` gives the entries.
  installed @11 (after :Data) -> (programs :List(InstalledProgram), isAll :Bool);
}

# Which program an entry is for.
struct Program {
  union {
    # The one with this name that came with the boot image.
    boot @0 :Text;
    # The installed one with this hash.
    installed @1 :Data;
  }
}

struct EntryStatus {
  name @0 :Text;
  # Its program's name, and if it was installed, its hash.
  program @1 :Text;
  installed @3 :Data;
  isRunning @2 :Bool;
}

struct InstalledProgram {
  hash @0 :Data;
  name @1 :Text;
}
