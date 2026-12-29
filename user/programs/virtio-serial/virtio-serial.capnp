@0xe5c0924d7f13ab86;
# The driver of a virtio serial port as a component
# (`interfaces/system/component.capnp`): it serves the port it is given
# (`interfaces/system/serial.capnp`). The device manager starts one for each.
#
# It can be started again at any time with the same imports, which is what to do
# when it fails: it resets the device first.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct VirtioSerialBootstrap $Component.program("virtio-serial")
    $Component.drives(["virtio:3"])
    $Component.exports([(name = "device", interface = "system/serial.capnp:SerialPort")])
    $Component.takesChannels
    # A page for each of its queues, with what goes through it.
    $Component.deviceMemory((reservation = 16384, limit = 16384))
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  matched @3 :Text;
}
