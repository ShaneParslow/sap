@0xbd52e0f6817a3c4e;
# The bridge as a component (`interfaces/system/component.capnp`): whoever is at the
# other end of the machine's serial port, or connects to it by TCP, calls sap's objects
# through it, and sap's programs call theirs, by standard Cap'n Proto RPC. `~/src/sap-linux`
# is that other end, on Linux.
#
# It gives access to one object, its argument, and to what calls on that give. Each
# connection is encrypted, and each end knows the other by its public key
# (`user/lib/secure`): `access` says who has to be there. What the other end gives, as its
# first object, is what the bridge exports as `remote`: that of whoever connected last.
# Calls on it fail while nobody is connected, and then with `disconnected`.
#
# The machine's key is the bridge's, and it keeps it in its state. Without one, it has a new
# key each time it starts.
# TODO: have a program for the key, once another than the bridge needs it; seal it before
# it is stored, once that can be (design/store.md in sap-docs): whoever has the disk has it.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct BridgeBootstrap $Component.program("bridge")
    $Component.exports([(name = "remote", interface = "")])
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 8388608),
                              priority = Component.servicePriority,
                              maxPriority = Component.servicePriority))
    $Native.parameters(()) {
  # What the other end is given.
  object @0 :UInt32 $Component.argument("");
  # The machine's devices, for its first serial port, if it has any.
  # TODO: have the port itself as the argument, once devices have names.
  devices @1 :UInt32 $Component.argument("system/devices.capnp:Devices");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  endpoint @3 :UInt32 $Component.serves;
  random @4 :UInt32 $Component.interface("system/random.capnp:Random");
  # Where it keeps the machine's key and its owner's (`BridgeState`).
  state @5 :UInt32 $Component.argument("system/store.capnp:StorageAccount") $Component.optional;
  # Who may connect. Anybody else is told so, and no more.
  access :union {
    # The machine's owner: whoever connects first by the serial port, which only its owner
    # can reach at first, and nobody else from then on. This needs a state.
    owner @6 :Void;
    # Whoever can open the line, or reach the machine by TCP.
    anybody @7 :Void;
    # Those with these public keys, 32 bytes each.
    keys @8 :List(Data);
  }
  # What to listen with for those who connect by TCP, and on which port. Without it, there
  # is only the serial port.
  network @9 :UInt32 $Component.argument("system/network.capnp:Network") $Component.optional;
  port @10 :UInt16;
}

# The value of its state's root.
struct BridgeState {
  # The machine's private key, and the public one of its owner, once it has one.
  key @0 :Data;
  owner @1 :Data;
}
