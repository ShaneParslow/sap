@0xd18b3f6047ce92a5;
# The session as a component (`interfaces/system/component.capnp`): it serves `Session`
# (`interfaces/system/session.capnp`), and has nothing but what it hands out.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct SessionBootstrap $Component.program("session")
    $Component.exports([(name = "session", interface = "system/session.capnp:Session")])
    $Component.defaultLimits((memory = (reservation = 524288, limit = 524288),
                              priority = Component.servicePriority))
    $Native.parameters((processBits = 18, cnodeBits = 6)) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  launcher @1 :UInt32 $Component.interface("system/launcher.capnp:Launcher");
  # What the request doesn't grant, the session doesn't have.
  power @2 :UInt32 $Component.held("power") $Component.optional;
  powerAtOnce @3 :UInt32 $Component.held("powerAtOnce") $Component.optional;
}
