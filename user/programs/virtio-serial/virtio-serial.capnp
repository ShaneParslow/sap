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
    $Component.exports([(name = "device", interface = "system/serial.capnp:SerialPort")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the device's registers.
  registers @1 :UInt32 $Component.argument("");
  # The handler of its interrupt line.
  interrupt @2 :UInt32 $Component.argument("");
  # Four pages that the device reads and writes, one for each of its queues with what
  # goes through it: what the device says about its ports, and is told about them; and
  # the bytes received, and sent. They are the device manager's, not this program's,
  # since the device may go on writing to them when this program has ended.
  events @3 :UInt32 $Component.argument("");
  requests @4 :UInt32 $Component.argument("");
  input @5 :UInt32 $Component.argument("");
  output @6 :UInt32 $Component.argument("");
  log @7 :UInt32 $Component.interface("system/log.capnp:Log");
  # Where they start in the page, in bytes. Other devices' may be in it too.
  registersOffset @8 :UInt32;
}
