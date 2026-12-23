@0xc3d8f1a6b24e7095;
# The supervisor as a component (`interfaces/system/component.capnp`): it
# runs the composition it is given, and compositions others start through it
# (`interfaces/system/supervisor.capnp`). The root task starts the first
# one.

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
  # The programs it can start.
  # TODO: read them from the store, by hash (M9).
  programs @2 :List(Program);
  # The authority to give address spaces their identifiers, which building
  # a process takes. Components may be granted it too, as "asidPool".
  asidPool @3 :UInt32 $Component.held("asidPool");
  # What the machine's memory is used for (`MemoryStatus`), to grant as
  # "memoryStatus" to components that look after the machine.
  memoryStatus @4 :UInt32 $Component.held("memoryStatus");
  # The machine's devices (`machine.capnp`), to grant as "machine" to the
  # device manager.
  machine @5 :UInt32 $Component.held("machine");
}

struct Program {
  # Its crate's name, for people.
  name @0 :Text;
  # The BLAKE3 hash of its image, which names it.
  hash @1 :Data;
  # Its executable: a static, position-independent ELF.
  image @2 :Data;
}
