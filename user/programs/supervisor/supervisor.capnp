@0xc3d8f1a6b24e7095;
# The supervisor as a component (`interfaces/system/component.capnp`): it
# runs the composition it is given, and compositions others start through it
# (`interfaces/system/supervisor.capnp`). The root task starts the first
# one, and the loader (`user/programs/loader`), which makes them run.

using Component = import "/system/component.capnp";
using Supervisor = import "/system/supervisor.capnp";
using Resolver = import "/system/resolver.capnp";

# Its bootstrap message. Everything it starts is paid from its own memory
# account, and runs at no higher priority than its own maximum.
struct SupervisorBootstrap $Component.program("supervisor") {
  # Its own composition, which it starts first. Its end is the supervisor's.
  composition @0 :Supervisor.Composition;
  # What components added to that composition at runtime may have of what the
  # supervisor holds.
  grants @1 :List(Resolver.Grant);
  # What it holds under these names, to grant to components: the authority to give
  # address spaces their identifiers, which building a process takes; what the machine's
  # memory is used for (`MemoryStatus`); and the machine's devices (`machine.capnp`).
  asidPool @2 :UInt32 $Component.held("asidPool");
  memoryStatus @3 :UInt32 $Component.held("memoryStatus");
  machine @4 :UInt32 $Component.held("machine");

  # The endpoint it receives on, with all rights: whoever starts it makes that, to give
  # the loader capabilities to it (`loader.capnp`).
  endpoint @5 :UInt32;
  # The loader: what to signal when there is something for it to do, and its memory
  # account with the control of that.
  loader @6 :UInt32;
  loadersAccount @7 :UInt32;
  loadersControl @8 :UInt32;
}
