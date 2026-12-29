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
    $Component.drives(["virtio:2"])
    $Component.exports([(name = "device", interface = "system/block.capnp:BlockDevice")])
    $Component.takesChannels
    # A page for its queue and one for the data.
    $Component.deviceMemory((reservation = 8192, limit = 8192))
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  matched @3 :Text;
}
