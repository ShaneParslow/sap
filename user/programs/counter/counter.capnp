@0xc72a6feca974c5e3;
# `counter` as a component (`interfaces/system/component.capnp`): a demo
# client. It calls a `Restartable` service a few times, writes what it
# answered to the log, and exits.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
#
# Its process takes up to 1 MiB; the rest is for its image while it is loaded, if it is an
# installed program.
struct CounterBootstrap $Component.program("counter")
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.programPriority))
    $Native.parameters((cnodeBits = 6, stackPages = 4)) {
  # The service to call.
  service @0 :UInt32 $Component.interface("test/restartable.capnp:Restartable");
  # Where its output goes.
  log @1 :UInt32 $Component.interface("system/log.capnp:Log");
  # How many calls to make.
  calls @2 :UInt32 = 3;
}
