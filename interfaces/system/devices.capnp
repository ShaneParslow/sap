@0xd6350f7be8a1c942;
# The machine's devices, as the device manager (`user/programs/devices`) gives
# them out: it finds them, starts a driver for each it knows, and hands on the
# drivers' interfaces.
#
# Whoever has this has every device, so a program that needs one should take the
# device as an argument (`component.capnp`), not import this.
# TODO: say what a device is (its place, its disk's identity), so that a request
# can name one; tell of devices that come and go.

using BlockDevice = import "block.capnp".BlockDevice;
using SerialPort = import "serial.capnp".SerialPort;

interface Devices {
  # How many block devices there are.
  blockDevices @0 () -> (count :UInt32);

  # The block device with this number, from 0. Which one has which number
  # doesn't change until the machine does.
  blockDevice @1 (number :UInt32) -> (device :BlockDevice);

  # The same for serial ports.
  serialPorts @2 () -> (count :UInt32);
  serialPort @3 (number :UInt32) -> (port :SerialPort);
}
