@0xd59c3e8b7f20a416;
# A device, as its driver gets it from the device manager (`user/programs/devices`): its
# registers, its interrupt, memory that it can use by itself (DMA), and what the machine's
# description says about it. A driver asks for what it needs when it starts, and uses it
# directly from then on.
#
# Every driver is started with the same bootstrap message, whatever it drives
# (`DriverBootstrap`), so the device manager needs to know nothing else about it.
#
# When a driver ends, its device may go on, and so write to memory that it was given. So that
# memory isn't the driver's: it stays with the device until the next driver has reset it and
# says so (`releaseMemory`).

using Cap = import "supervisor.capnp".Cap;

interface Device {
  # The page with the device's registers number `index`, from 0, in the order in which the
  # machine's description has them, and where they start in it, in bytes. Other devices' may
  # be in the page too. Fails if there are none.
  # TODO: more than a page, for a device that needs them.
  registers @0 (index :UInt32) -> (frame :Capability, offset :UInt32);

  # The handler of the device's interrupt line. Fails if it has none.
  # TODO: several, for a device that has them.
  interrupt @1 () -> (handler :Capability);

  # Take back all memory that was allocated for the device, by this driver or one before it.
  # Only for when the device was reset, and uses none of it any more. A driver calls this
  # before it allocates.
  releaseMemory @2 () -> ();

  # At least `size` bytes of memory in one piece, all zero, for the device to use: its pages,
  # in order, and the address of the first as the device has it. Overloaded if there isn't
  # that much, or the device has as much as it may.
  # The device can't be told addresses of more than `addressBits` bits, whatever machine it is
  # in; what the machine's buses let it reach is taken care of.
  # `coherent` says whether the device and the CPUs' caches agree on what is in it. If not,
  # the pages may only be mapped past the caches: the device reads and writes behind them.
  # That depends on the machine, not on the kind of device.
  # TODO: larger pages, for more than a message has capabilities (64 KiB).
  allocate @3 (size :UInt64, addressBits :UInt8 = 64)
      -> (frames :List(Cap), address :UInt64, coherent :Bool);

  # What the machine's description, a device tree, has under `name` for the device, as it is
  # there; `found` is false if it has nothing.
  property @4 (name :Text) -> (found :Bool, value :Data);
}

# How the bootstrap message of every driver starts. A capability is the index of one of its
# imports.
struct DriverBootstrap {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32;
  # The `Device` that it drives.
  device @1 :UInt32;
  log @2 :UInt32;
}
