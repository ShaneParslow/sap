@0xb7e41c9a5d2f8063;
# The loader (`interfaces/system/loader.capnp`): it builds and starts the processes of
# the components its supervisor runs. The root task starts it, beside the supervisor.

using Component = import "/system/component.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct LoaderBootstrap $Component.program("loader") {
  # The supervisor's `Loading`, and the notification that says when to ask it.
  loading @0 :UInt32;
  signal @1 :UInt32;
  # The authority to give address spaces their identifiers.
  asidPool @2 :UInt32 $Component.held("asidPool");
  # The programs it can start.
  # TODO: only what the store needs to run, and the rest in there.
  programs @3 :List(Program);
}

struct Program {
  # Its crate's name, for people.
  name @0 :Text;
  # The BLAKE3 hash of its image, which names it here.
  hash @1 :Data;
  # Its executable: a static, position-independent ELF.
  image @2 :Data;
}
