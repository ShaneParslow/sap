@0xd87b1f6e02c943a5;
# Serial ports: bytes both ways, in order, between this machine and whatever is at the
# other end of the line, as their drivers serve them (`user/programs/virtio-serial`).
#
# Whoever is at the other end may go, and somebody else come, and a port doesn't say so.
# What needs to know has it in the bytes (`user/lib/line`).
#
# Calls are Cap'n Proto RPC, by the kernel only for now, so each has some hundred bytes.
# A driver that fails is started again behind the same capability; what was on its way
# is lost.
# TODO: channels, for more bytes a call, once a call on one can be answered later.

interface SerialPort {
  # The next bytes from the other end, as many as there are and the answer has room for.
  # Waits until there are some. One call at a time may wait.
  read @0 () -> (data :Data);

  # Send `data` to the other end. Waits while that takes no more. If there is nobody, it
  # may be lost.
  write @1 (data :Data) -> ();
}
