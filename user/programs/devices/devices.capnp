@0xf3a6d07b52e81c94;
# The device manager as a component (`interfaces/system/component.capnp`): it
# serves the machine's devices (`interfaces/system/devices.capnp`), through
# drivers that it starts and pays for.
#
# It can be started again at any time: it takes everything made from the
# machine's devices back first.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
# Its reservation covers the drivers of a few devices.
struct DevicesBootstrap $Component.program("devices")
    $Component.exports([(name = "devices", interface = "system/devices.capnp:Devices")])
    $Component.defaultLimits((memory = (reservation = 10485760, limit = 33554432),
                              priority = Component.servicePriority,
                              maxPriority = Component.driverPriority))
    $Native.parameters((cnodeBits = 9)) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The machine's devices (`machine.capnp`).
  machine @1 :UInt32 $Component.held("machine");
  # What it starts the drivers with.
  supervisor @2 :UInt32 $Component.held("supervisor");
  log @3 :UInt32 $Component.interface("system/log.capnp:Log");
  # What it can start, for the devices that each says it drives: the first that drives a
  # device gets it. Devices that none does are left alone.
  drivers @4 :List(Component.Manifest) $Component.drivers;
  # What drivers get for single devices, whatever the device tree says.
  settings @5 :List(DeviceSettings);
}

# The settings of the driver of one device.
struct DeviceSettings {
  # The device, by its path in the device tree: "/soc/ethernet@1f2a2000".
  device @0 :Text;
  # The bootstrap struct of its driver, with only what is to be set. A field that is empty here
  # is as the device tree has it, or else up to the driver. In a request file, a constant
  # (`(device = "...", settings = .ethernet)`).
  settings @1 :AnyPointer;
}
