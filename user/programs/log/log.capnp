@0xc284eaf32ad8ef59;
# The log service as a component (`interfaces/system/component.capnp`): it
# serves the log (`interfaces/system/log.capnp`).

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct LogBootstrap $Component.program("log")
    $Component.exports([(name = "log", interface = "system/log.capnp:Log")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.servicePriority))
    $Native.parameters((stackPages = 12)) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
}
