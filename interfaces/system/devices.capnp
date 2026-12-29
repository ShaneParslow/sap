@0xd6350f7be8a1c942;
# The machine's devices, as the device manager (`user/programs/devices`) gives
# them out: it finds them, starts a driver for each it knows, and hands on the
# drivers' interfaces.
#
# Whoever has this has every device, so a program that needs one should take the
# device as an argument (`component.capnp`), not import this.
# TODO: say what a device is (its place, its disk's identity), so that a request
# can name one; tell of devices that come and go.

interface Devices {
  # The devices that serve the interface with this id, the one that their driver exports:
  # `BlockDevice` (`block.capnp`), `EthernetDevice` (`ethernet.capnp`), `Random`
  # (`random.capnp`), `SerialPort` (`serial.capnp`), `Watchdog` (`watchdog.capnp`), or any
  # other. Each is a number, which doesn't change until the machine does.
  #
  # Programs that want random bytes or the network ask those who share such a device: the
  # programs `random` and `network`.
  list @0 (interface :UInt64) -> (devices :List(UInt32));

  # The device with this number, which serves the interface that it was listed for.
  open @1 (device :UInt32) -> (device :Capability);
}
