@0xb4d0c7e1593fa286;
# Ethernet devices: whole frames to and from the network that a machine is plugged into, as
# their drivers serve them (`user/programs/virtio-ethernet`). Who speaks TCP/IP over them is
# the program `network` (`user/programs/network`).
#
# As on any Ethernet, a frame may be lost: whoever needs to know that one arrived has the
# other end say so. A driver that fails is started again behind the same capability; what was
# on its way is lost too.
#
# Calls are Cap'n Proto RPC, and need a channel, as the kernel's have no room for a frame.
# TODO: buffers shared with the caller, for a network faster than this copies.

interface EthernetDevice {
  # The device's address, 6 bytes, and the length of the longest frame it takes, with its
  # header of 14 bytes and without its checksum, which the device makes and checks.
  info @0 () -> (address :Data, longest :UInt32);

  # The next frames that arrived, in order: as many as there are and the answer has room
  # for. Waits until there is one. One call at a time may wait. The device keeps a few
  # until they are asked for, and drops others.
  receive @1 () -> (frames :List(Data));

  # Send `frames`, in order. If the device still has too many to send from before, it
  # takes only the first `taken` of them, and drops the rest.
  send @2 (frames :List(Data)) -> (taken :UInt32);
}
