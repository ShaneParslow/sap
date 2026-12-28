@0x95c8e2d07f416ab3;
# The program that speaks TCP/IP, as a component (`interfaces/system/component.capnp`). What
# it serves is `Network` (`interfaces/system/network.capnp`), over the machine's first
# Ethernet device. It has its address from the network (DHCP), or from who starts it.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct NetworkBootstrap $Component.program("network")
    $Component.exports([(name = "network", interface = "system/network.capnp:Network")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 16777216),
                              priority = Component.servicePriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # The machine's devices. Without an Ethernet device among them, it isn't on any network,
  # and every call fails.
  # TODO: have the device itself as the argument, once devices have names.
  devices @1 :UInt32 $Component.interface("system/devices.capnp:Devices");
  # What makes its numbers hard to guess for those who would send in another's name.
  random @2 :UInt32 $Component.interface("system/random.capnp:Random");
  log @3 :UInt32 $Component.interface("system/log.capnp:Log");
  # Its address, and how many bits of it the machines have in common that it reaches
  # directly, for a network that gives out none, such as a cable to another computer:
  # "10.77.0.2/24". It reaches no others then, and asks nobody for the addresses of names.
  # Empty to ask the network.
  address @4 :Text;
}
