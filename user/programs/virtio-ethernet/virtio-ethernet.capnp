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
    $Component.drives(["virtio:1"])
    $Component.exports([(name = "device", interface = "system/ethernet.capnp:EthernetDevice")])
    $Component.takesChannels
    # A page for its queues, 4 for frames that arrive and 2 for those to send.
    $Component.deviceMemory((reservation = 28672, limit = 28672))
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  matched @3 :Text;
}
