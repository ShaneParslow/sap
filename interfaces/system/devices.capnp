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
using EthernetDevice = import "ethernet.capnp".EthernetDevice;
using Random = import "random.capnp".Random;
using SerialPort = import "serial.capnp".SerialPort;
using Watchdog = import "watchdog.capnp".Watchdog;

interface Devices {
  # How many block devices there are.
  blockDevices @0 () -> (count :UInt32);

  # The block device with this number, from 0. Which one has which number
  # doesn't change until the machine does.
  blockDevice @1 (number :UInt32) -> (device :BlockDevice);

  # The same for serial ports.
  serialPorts @2 () -> (count :UInt32);
  serialPort @3 (number :UInt32) -> (port :SerialPort);

  # The same for sources of random bytes. Programs that want some ask the program `random`
  # (`random.capnp`).
  randomDevices @4 () -> (count :UInt32);
  randomDevice @5 (number :UInt32) -> (device :Random);

  # The same for Ethernet devices. Programs that talk to others over the network ask the
  # program `network` (`network.capnp`).
  ethernetDevices @6 () -> (count :UInt32);
  ethernetDevice @7 (number :UInt32) -> (device :EthernetDevice);

  # The same for watchdogs.
  watchdogs @8 () -> (count :UInt32);
  watchdog @9 (number :UInt32) -> (device :Watchdog);
}
