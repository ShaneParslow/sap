@0x9753cde8f8950634;
# `tally` as a component (`interfaces/system/component.capnp`): a test program
# that keeps state. It counts how often it has run, and exits with the
# count, or with 0 if the store refuses.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";
using Store = import "/system/store.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct TallyBootstrap $Component.program("tally")
    $Component.finishes
    $Component.defaultLimits((memory = (reservation = 1048576, limit = 1048576),
                              priority = Component.programPriority))
    $Native.parameters((cnodeBits = 6, stackPages = 8)) {
  # Where it keeps the count.
  state @0 :UInt32 $Component.argument("system/store.capnp:StorageAccount");
  # Where its output goes.
  log @1 :UInt32 $Component.interface("system/log.capnp:Log");
  # Exit with 0 once it has counted, for whom another code is a failure.
  isQuiet @2 :Bool;
  # Has to be empty when it starts.
  temporary @3 :UInt32 $Component.argument("system/store.capnp:StorageAccount");
  # Once it has counted, stay until it is asked to finish.
  stays @4 :Bool;
}

# What the root of its storage account has: the count is in another ref, which
# it only finds again through the capability kept here.
struct TallyState {
  count @0 :Store.Ref;
}

struct Count {
  runs @0 :UInt64;
}
