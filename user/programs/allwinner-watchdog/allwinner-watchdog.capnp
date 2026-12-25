@0xf24b801a0eb9abe9;
# The driver of the watchdog in Allwinner's D1 as a component
# (`interfaces/system/component.capnp`): it serves it (`interfaces/system/watchdog.capnp`).
# The device manager starts it.
#
# It can be started again at any time with the same imports. The watchdog goes on
# meanwhile, and then waits for a call.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct AllwinnerWatchdogBootstrap $Component.program("allwinner-watchdog")
    $Component.exports([(name = "device", interface = "system/watchdog.capnp:Watchdog")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152), priority = 255))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the device's registers, and where they start in it, in bytes. The
  # machine's other timers are in it too.
  registers @1 :UInt32 $Component.argument("");
  registersOffset @2 :UInt32;
  log @3 :UInt32 $Component.interface("system/log.capnp:Log");
}
