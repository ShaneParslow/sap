@0xc8e25f0a7b3d9164;
# The driver of the Ethernet device in SigmaStar's SSD202D as a component
# (`interfaces/system/component.capnp`): it serves the device
# (`interfaces/system/ethernet.capnp`). The device manager starts it.
#
# It can be started again at any time with the same imports, which is what to do when it
# fails: it stops the device first, and sets it up anew.

using Component = import "/system/component.capnp";
using Devicetree = import "/system/devicetree.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct SigmastarEthernetBootstrap $Component.program("sigmastar-ethernet")
    $Component.drives(["compatible:mstar,msc313-emac"])
    $Component.exports([(name = "device", interface = "system/ethernet.capnp:EthernetDevice")])
    $Component.takesChannels
    # A page for its ring, 4 for frames that arrive and 2 for those to send.
    $Component.deviceMemory((reservation = 28672, limit = 28672))
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.driverPriority))
    $Native.parameters(()) {
  # As every driver (`DriverBootstrap` in `interfaces/system/device.capnp`).
  endpoint @0 :UInt32 $Component.serves;
  device @1 :UInt32 $Component.argument("system/device.capnp:Device");
  log @2 :UInt32 $Component.interface("system/log.capnp:Log");
  matched @3 :Text;
  # The Ethernet address it is to have, of 6 bytes; without one, that which it has already.
  address @4 :Data $Devicetree.property("local-mac-address");
}
