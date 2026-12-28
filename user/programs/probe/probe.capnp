@0x994ed1e010dfb509;
# `probe` as a component (`interfaces/system/component.capnp`): a test
# program that takes an argument. It calls the service it is given once and
# exits with the answer, so whoever started it can tell which service that
# was.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct ProbeBootstrap $Component.program("probe")
    $Component.defaultLimits((memory = (reservation = 1048576, limit = 1048576),
                              priority = Component.programPriority))
    $Native.parameters((cnodeBits = 6, stackPages = 4)) {
  # The service to call.
  service @0 :UInt32 $Component.argument("test/restartable.capnp:Restartable");
}
