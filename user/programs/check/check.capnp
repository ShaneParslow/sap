@0xaa31abaf4b600755;
# `check` as a component (`interfaces/system/component.capnp`): the program
# that checks the runtime and the services. Besides its imports
# it has a memory account (`process_slot::ACCOUNT`), whose chunks are the
# untyped memory the checks use.
# TODO: capability fields once RPC brings capability tables (M6).

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports. The stack is
# large because the checks have their messages there, and the compiler puts several of
# them in one frame.
struct CheckBootstrap $Component.program("check")
    $Component.defaultLimits((memory = (reservation = 41943040, limit = 58720256),
                              priority = Component.programPriority,
                              maxPriority = Component.driverPriority))
    $Native.parameters((processBits = 22, cnodeBits = 12, stackPages = 32)) {
  # The ASID pool, for address spaces of the processes the checks start.
  asidPool @0 :UInt32 $Component.held("asidPool");
  # The Supervisor interface, and the hash of `peer`, for starting it
  # through the interface.
  supervisor @1 :UInt32 $Component.held("supervisor");
  peerHash @2 :Data $Component.imageHash("peer");
  # The log, which the checks' output goes to.
  log @3 :UInt32 $Component.interface("system/log.capnp:Log");
  # A service its supervisor restarts when it fails.
  restartable @4 :UInt32 $Component.interface("test/restartable.capnp:Restartable");
  # The hash of `counter`, for composing with it.
  counterHash @5 :Data $Component.imageHash("counter");
  # The resolver, to fill compositions.
  resolver @6 :UInt32 $Component.interface("system/resolver.capnp:Resolver");
  # A server that keeps the channels opened to it (`peer`'s `keepChannels`),
  # which serves nothing else.
  keeper @7 :UInt32 $Component.interface("test/restartable.capnp:Restartable");
  # What the machine's memory is used for (`MemoryStatus`).
  memoryStatus @8 :UInt32 $Component.held("memoryStatus");
  # The hash of `store`, for stores of its own.
  storeHash @9 :Data $Component.imageHash("store");
  # The hash of `launcher`, to start it with a state of check's.
  launcherHash @10 :Data $Component.imageHash("launcher");
  # The machine's devices, for a device manager that check starts and stops, and
  # its hash and that of the driver it starts.
  machine @11 :UInt32 $Component.held("machine");
  devicesHash @12 :Data $Component.imageHash("devices");
  virtioBlockHash @13 :Data $Component.imageHash("virtio-block");
  # Which of the checks to run.
  part @14 :Part;
  # The hashes of the driver of random devices, and of `random`.
  virtioRandomHash @15 :Data $Component.imageHash("virtio-random");
  randomHash @16 :Data $Component.imageHash("random");
  # And of the driver of Ethernet devices.
  virtioEthernetHash @17 :Data $Component.imageHash("virtio-ethernet");
  # And of the program that speaks TCP/IP.
  networkHash @18 :Data $Component.imageHash("network");
  # And of the driver of the D1's watchdog.
  watchdogHash @19 :Data $Component.imageHash("watchdog");
  # And of the driver of the Ethernet device in SigmaStar's SSD202D.
  sigmastarEthernetHash @20 :Data $Component.imageHash("sigmastar-ethernet");
  # And of its random number generator.
  sigmastarRandomHash @21 :Data $Component.imageHash("sigmastar-random");
}

enum Part {
  all @0;
  # The runtime, processes, channels and calls.
  runtime @1;
  # The store, the launcher, disks and memory accounts, and attacks on all of it.
  services @2;
  # What the supervisor does for components.
  supervisor @3;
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
