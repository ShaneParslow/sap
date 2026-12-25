@0xbd52e0f6817a3c4e;
# The bridge as a component (`interfaces/system/component.capnp`): whoever is at the
# other end of the machine's serial port calls sap's objects through it, and sap's
# programs call theirs, by standard Cap'n Proto RPC. `~/src/sap-linux` is that other end,
# on Linux.
#
# It gives access to one object, its argument, and to what calls on that give. Anybody
# who can open the line has that: nothing here asks who it is. What the other end gives,
# as its first object, is what the bridge exports as `remote`. Calls on that fail while
# nobody is connected, and then with `disconnected`.
# TODO: the two machines' identities, and an encrypted connection, before anything but a
# line that one trusts carries this (design/network.md in sap-docs).

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct BridgeBootstrap $Component.program("bridge")
    $Component.exports([(name = "remote", interface = "")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 8388608),
                              priority = 255, maxPriority = 255))
    $Native.parameters(()) {
  # What the other end is given.
  object @0 :UInt32 $Component.argument("");
  # The machine's devices, for its first serial port.
  # TODO: have the port itself as the argument, once devices have names.
  devices @1 :UInt32 $Component.argument("system/devices.capnp:Devices");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  endpoint @3 :UInt32 $Component.serves;
}
