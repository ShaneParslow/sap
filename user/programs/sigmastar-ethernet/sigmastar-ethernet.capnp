@0xc8e25f0a7b3d9164;
# The driver of the Ethernet device in SigmaStar's SSD202D as a component
# (`interfaces/system/component.capnp`): it serves the device
# (`interfaces/system/ethernet.capnp`). The device manager starts it.
#
# It can be started again at any time with the same imports, which is what to do when it
# fails: it stops the device first, and sets it up anew.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct SigmastarEthernetBootstrap $Component.program("sigmastar-ethernet")
    $Component.exports([(name = "device", interface = "system/ethernet.capnp:EthernetDevice")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The page with the registers that take 16 bits at a time, of which this uses the maker's
  # own, and where they start in it, in bytes.
  setup @1 :UInt32 $Component.argument("");
  setupOffset @2 :UInt32;
  # The same for those that take 32 bits.
  registers @3 :UInt32 $Component.argument("");
  registersOffset @4 :UInt32;
  # The handler of its interrupt line.
  interrupt @5 :UInt32 $Component.argument("");
  # Pages that the device reads and writes: one that says where frames may arrive, four for
  # those frames, and two for frames to send, with two frames in each. They are the device
  # manager's, not this program's, since the device may go on writing to them when this
  # program has ended.
  ring @6 :UInt32 $Component.argument("");
  received0 @7 :UInt32 $Component.argument("");
  received1 @8 :UInt32 $Component.argument("");
  received2 @9 :UInt32 $Component.argument("");
  received3 @10 :UInt32 $Component.argument("");
  sent0 @11 :UInt32 $Component.argument("");
  sent1 @12 :UInt32 $Component.argument("");
  log @13 :UInt32 $Component.interface("system/log.capnp:Log");
  # What to add to a physical address, wrapping around, for the device's address of it.
  dmaOffset @14 :UInt32;
  # The Ethernet address it is to have, 6 bytes. If empty, it keeps the one it has.
  address @15 :Data;
}
