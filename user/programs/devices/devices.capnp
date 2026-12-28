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
  # The driver of virtio block devices.
  virtioBlock @4 :Data $Component.imageHash("virtio-block");
  # And of virtio serial ports.
  virtioSerial @5 :Data $Component.imageHash("virtio-serial");
  # And of virtio entropy devices.
  virtioRandom @6 :Data $Component.imageHash("virtio-random");
  # And of virtio network devices.
  virtioEthernet @7 :Data $Component.imageHash("virtio-ethernet");
  # The driver of the boards' watchdogs.
  watchdog @8 :Data $Component.imageHash("watchdog");
  # The driver of the Ethernet device in SigmaStar's SSD202D.
  sigmastarEthernet @9 :Data $Component.imageHash("sigmastar-ethernet");
  # And of its random number generator.
  sigmastarRandom @10 :Data $Component.imageHash("sigmastar-random");
}
