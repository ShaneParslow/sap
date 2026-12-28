@0xb3d97e51c2a4f86d;
# `primes` as a component (`interfaces/system/component.capnp`): counts the primes below a
# number, and keeps how far it got.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";
using Store = import "/system/store.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct PrimesBootstrap $Component.program("primes")
    $Component.finishes
    $Component.defaultLimits((memory = (reservation = 1048576, limit = 1048576),
                              priority = Component.programPriority))
    $Native.parameters((processBits = 18, cnodeBits = 6, stackPages = 8)) {
  # Where it keeps how far it got, in the root.
  state @0 :UInt32 $Component.argument("system/store.capnp:StorageAccount");
  # Where its output goes.
  log @1 :UInt32 $Component.interface("system/log.capnp:Log");
  # It counts the primes below this.
  below @2 :UInt64 = 1000;
}

# What it keeps: how many primes there are below `searched`.
struct Progress {
  searched @0 :UInt64;
  found @1 :UInt64;
}
