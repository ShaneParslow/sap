@0x8d4f0be2619c7a53;
# The driver of a virtio block device as a component
# (`interfaces/system/component.capnp`): it serves the device it is given
# (`interfaces/system/block.capnp`). The device manager starts one for each.
#
# It can be started again at any time with the same imports, which is what to do
# when it fails: it resets the device first.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct VirtioBlockBootstrap $Component.program("virtio-block")
    $Component.exports([(name = "device", interface = "system/block.capnp:BlockDevice")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the device's registers.
  registers @1 :UInt32 $Component.argument("");
  # The handler of its interrupt line.
  interrupt @2 :UInt32 $Component.argument("");
  # Two pages that the device reads and writes: for its queue, and for the
  # blocks. They are the device manager's, not this program's, since the device
  # may go on writing to them when this program has ended.
  queue @3 :UInt32 $Component.argument("");
  buffer @4 :UInt32 $Component.argument("");
  log @5 :UInt32 $Component.interface("system/log.capnp:Log");
  # Where they start in the page, in bytes. Other devices' may be in it too.
  registersOffset @6 :UInt32;
}
