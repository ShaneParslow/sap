@0xaa31abaf4b600755;
# `check` as a component (`interfaces/system/component.capnp`): the program
# that checks the runtime and the services. Besides its imports
# it has a memory account (`process_slot::ACCOUNT`), whose chunks are the
# untyped memory the checks use.
# TODO: capability fields once RPC brings capability tables (M6).

using Component = import "/system/component.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct CheckBootstrap $Component.program("check")
    $Component.defaultLimits((memory = (reservation = 33554432, limit = 50331648, processBits = 21),
                              priority = 255, maxPriority = 255, cnodeBits = 12, stackPages = 16)) {
  # The ASID pool, for address spaces of the processes the checks start.
  asidPool @0 :UInt32 $Component.held("asidPool");
  # The Supervisor interface, and the hash of `peer`, for starting it
  # through the interface.
  supervisor @1 :UInt32 $Component.held("supervisor");
  peerHash @2 :Data $Component.programHash("peer");
  # The log, which the checks' output goes to.
  log @3 :UInt32 $Component.interface("system/log.capnp:Log");
  # A service its supervisor restarts when it fails.
  restartable @4 :UInt32 $Component.interface("test/restartable.capnp:Restartable");
  # The hash of `counter`, for composing with it.
  counterHash @5 :Data $Component.programHash("counter");
  # The resolver, to fill compositions.
  resolver @6 :UInt32 $Component.interface("system/resolver.capnp:Resolver");
  # A server that keeps the channels opened to it (`peer`'s `keepChannels`),
  # which serves nothing else.
  keeper @7 :UInt32 $Component.interface("test/restartable.capnp:Restartable");
  # What the machine's memory is used for (`MemoryStatus`).
  memoryStatus @8 :UInt32 $Component.held("memoryStatus");
  # The top storage account of a store that is for check alone.
  store @9 :UInt32 $Component.interface("system/store.capnp:StorageAccount");
  # The hash of `store`, for a store with little memory.
  storeHash @10 :Data $Component.programHash("store");
  # The hash of `launcher`, to start it with a state of check's.
  launcherHash @11 :Data $Component.programHash("launcher");
  # The machine's devices, for a device manager that check starts and stops, and
  # its hash and that of the driver it starts.
  machine @12 :UInt32 $Component.held("machine");
  devicesHash @13 :Data $Component.programHash("devices");
  virtioBlockHash @14 :Data $Component.programHash("virtio-block");
}

# What the checks of the store keep in it.
struct Sample {
  number @0 :UInt64;
  text @1 :Text;
  links @2 :List(Link);

  struct Link {
    to @0 :Capability;
  }
}
