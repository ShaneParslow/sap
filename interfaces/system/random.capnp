@0xc2874be95d10f36a;
# Random bytes that nobody can predict, for keys and whatever else has to be a secret, or
# has to differ from everybody else's.
#
# Two kinds of servers have this interface. A device's driver
# (`user/programs/virtio-random` and others) gives what its device does, as fast as that is. The
# program `random` (`user/programs/random`) is what everybody else uses: it takes a little
# from a device, and makes any number of bytes of it.
#
# Calls are Cap'n Proto RPC, by the kernel only, so one has some hundred bytes.
# `sap-channel` isn't for this: whoever needs many makes them itself from 32 of these.

interface Random {
  # `count` random bytes, which nobody was given before. Fails if the answer has no room
  # for as many, and if the machine has nothing to take them from: there are never any that
  # are only somewhat random.
  bytes @0 (count :UInt32) -> (data :Data);
}
