@0xae50d7c3914b6f28;
# The program that gives all others random bytes, as a component
# (`interfaces/system/component.capnp`). What it serves is `Random`
# (`interfaces/system/random.capnp`), and it takes its own from the machine's first random
# device.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct RandomBootstrap $Component.program("random")
    $Component.exports([(name = "random", interface = "system/random.capnp:Random")])
    $Component.defaultLimits((memory = (reservation = 1048576, limit = 1048576),
                              priority = Component.servicePriority))
    $Native.parameters((processBits = 19)) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The machine's devices. Without a random one among them, every call fails.
  devices @1 :UInt32 $Component.interface("system/devices.capnp:Devices");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
}
