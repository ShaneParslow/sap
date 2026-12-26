@0xf0b6d2a95c3e4871;
# Between a supervisor and the loader (design/loader.md in sap-docs). The supervisor
# makes what a component is to others: its name, account, capabilities, exports and
# restarts. The loader makes it run. Nothing here says how: no pages, addresses, threads
# or image formats.
#
# The supervisor waits for nobody, so it doesn't call the loader. It signals the loader's
# notification when there is something to do, and the loader takes what there is.
#
# TODO: runtimes that run several components in their own process, as loaders of their
# programs' format: they say that one runs or has ended, and hear when to stop one.

using Component = import "component.capnp";

# What the supervisor serves to the loader.
interface Loading {
  # The next thing to do, or `nothing`: answered at once.
  next @0 () -> (job :Job);
}

struct Job {
  union {
    nothing @0 :Void;
    run @1 :Run;
  }
}

# A component to run.
struct Run {
  # Its name, or the beginning of it, for people.
  name @0 :Text;
  # Where to say what becomes of it.
  running @1 :Running;

  # The BLAKE3 hash of the program's image. The loader starts nothing with another.
  imageHash @2 :Data;
  # The image's format, and what is for its loader alone (`Component.Manifest`). The
  # supervisor passes it on unread.
  format @3 :UInt64;
  parameters @9 :AnyPointer;

  # How long its bootstrap message is, in bytes (`Running.bootstrap`).
  bootstrapSize @4 :UInt32;
  # A CNode with its capabilities, which are for the component alone. A slot's number is
  # its address in it: the one to its parent (`sap_process::parent`), its memory account,
  # and then its imports, as many as `imports`.
  #
  # If it `hasImage`, the next one is for the loader: the `Blob` to read its image from.
  # Without, the loader has the program itself. The loader opens the channel for that with
  # the component's parent capability, so the component pays for it, as for one of its own,
  # and is the client. When the component is stopped meanwhile, the channel is hung up. So
  # the loader hears of that even if it waits for a source that never answers.
  capabilities @5 :Capability;
  imports @6 :UInt32;
  hasImage @10 :Bool;

  # Its thread's priority, and the highest it may give its own threads.
  priority @7 :UInt8;
  maxPriority @8 :UInt8;
  # The number of the CPU it runs on, with all its threads that it puts on no other.
  cpu @11 :UInt32;
}

# One component, to the loader. It is the loader's until it was handed over or failed;
# after that, this answers no more.
interface Running {
  # It is complete, and runs by itself from now on: the loader keeps nothing of it and
  # hears nothing of it again. `parts` holds all that it is made of, which is from the
  # component's account. The supervisor doesn't look inside. It ends the component by
  # ending the account.
  handOver @0 (parts :Capability) -> ();
  # It couldn't be started; no wonder if it was stopped meanwhile.
  failed @1 (why :StartFailure) -> (wasStopped :Bool);
  # Its bootstrap message from byte `offset` on, as much as an answer has room for.
  bootstrap @2 (offset :UInt32) -> (data :Data);
}

# Why a component couldn't be started.
enum StartFailure {
  # The loader has no image with this hash.
  noSuchImage @0;
  # Its image isn't one that the loader can run, or not as its description says: too many
  # imports, or too large a stack.
  badProgram @1;
  # What it is built from doesn't fit in its account, or it doesn't fit in that.
  tooLittleMemory @2;
  # Something else, which the loader prints.
  failed @3;
  # Nothing here loads programs of its format.
  unknownFormat @4;
  # Where its image was to come from didn't give it, or gave something else than what has
  # the hash.
  badSource @5;
}

# The badges of the first loader's capabilities to its supervisor, which whoever starts
# both (the root task) mints from the supervisor's endpoint: its `Loading`, and the
# capability to its parent, as the first instance that the supervisor has.
const loading :UInt64 = 0x0600000000000000;
const loadersParent :UInt64 = 0x0100000000000000;
