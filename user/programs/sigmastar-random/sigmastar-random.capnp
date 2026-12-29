@0xb35d90e6c17f248a;
# The driver of the random number generator in SigmaStar's SSD202D as a component
# (`interfaces/system/component.capnp`): it serves the random bytes that the device gives
# (`interfaces/system/random.capnp`). The device manager starts it.
#
# It can be started again at any time with the same imports.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct SigmastarRandomBootstrap $Component.program("sigmastar-random")
    $Component.drives(["compatible:mstar,msc313-rng"])
    $Component.exports([(name = "device", interface = "system/random.capnp:Random")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  matched @3 :Text;
}
