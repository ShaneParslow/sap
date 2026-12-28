@0xa91f6e3bd2470c58;
# The driver of a virtio network device as a component
# (`interfaces/system/component.capnp`): it serves the device it is given
# (`interfaces/system/ethernet.capnp`). The device manager starts one for each.
#
# It can be started again at any time with the same imports, which is what to do when it
# fails: it resets the device first.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct VirtioEthernetBootstrap $Component.program("virtio-ethernet")
    $Component.exports([(name = "device", interface = "system/ethernet.capnp:EthernetDevice")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the device's registers, and where they start in it, in bytes. Other
  # devices' may be in it too.
  registers @1 :UInt32 $Component.argument("");
  registersOffset @2 :UInt32;
  # The handler of its interrupt line.
  interrupt @3 :UInt32 $Component.argument("");
  # Pages that the device reads and writes: one for its queues, four for the frames that
  # arrive, and two for those to send, with two frames in each. They are the device
  # manager's, not this program's, since the device may go on writing to them when this
  # program has ended.
  queues @4 :UInt32 $Component.argument("");
  received0 @5 :UInt32 $Component.argument("");
  received1 @6 :UInt32 $Component.argument("");
  received2 @7 :UInt32 $Component.argument("");
  received3 @8 :UInt32 $Component.argument("");
  sent0 @9 :UInt32 $Component.argument("");
  sent1 @10 :UInt32 $Component.argument("");
  log @11 :UInt32 $Component.interface("system/log.capnp:Log");
}
