@0xf24b801a0eb9abe9;
# The driver of a board's watchdog as a component (`interfaces/system/component.capnp`): it
# serves it (`interfaces/system/watchdog.capnp`). The device manager starts it.
#
# It can be started again at any time with the same imports. The watchdog goes on
# meanwhile, and then waits for a call.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct WatchdogBootstrap $Component.program("watchdog")
    $Component.exports([(name = "device", interface = "system/watchdog.capnp:Watchdog")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
}
