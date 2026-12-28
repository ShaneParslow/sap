@0x96e1c0357bd8f24e;
# The driver of a virtio entropy device as a component
# (`interfaces/system/component.capnp`): it serves the random bytes that the device gives
# (`interfaces/system/random.capnp`). The device manager starts one for each.
#
# It can be started again at any time with the same imports, which is what to do when it
# fails: it resets the device first.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct VirtioRandomBootstrap $Component.program("virtio-random")
    $Component.exports([(name = "device", interface = "system/random.capnp:Random")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the device's registers, and where they start in it, in bytes. Other
  # devices' may be in it too.
  registers @1 :UInt32 $Component.argument("");
  registersOffset @5 :UInt32;
  # The handler of its interrupt line.
  interrupt @2 :UInt32 $Component.argument("");
  # A page that the device reads and writes. It is the device manager's, not this
  # program's, since the device may go on writing to it when this program has ended.
  queue @3 :UInt32 $Component.argument("");
  log @4 :UInt32 $Component.interface("system/log.capnp:Log");
}
