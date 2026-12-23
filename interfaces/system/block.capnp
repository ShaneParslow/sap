@0xe91b3a5c70d8f264;
# Block devices: disks, read and written in blocks by number, as their drivers
# serve them (`user/programs/virtio-block`).
#
# Calls are Cap'n Proto RPC. The kernel's calls have room for one block; a
# channel, for `maxCount` of them.
#
# A driver that fails is started again behind the same capabilities. A call it
# didn't answer may or may not have been carried out; doing it again is safe.
# TODO: a capability to a range of blocks (partitions); discarding blocks;
# several requests at once; buffers shared with the caller, for large transfers.

interface BlockDevice {
  # The size of a block in bytes, how many there are, the most of them one call
  # can read or write, and whether writing fails always.
  info @0 () -> (blockSize :UInt32, count :UInt64, maxCount :UInt32, readOnly :Bool);

  # `count` blocks from block `first` on.
  read @1 (first :UInt64, count :UInt32) -> (data :Data);

  # Write `data`, a number of whole blocks, from block `first` on. If power
  # fails before the next `flush` is answered, each block may have its new
  # content, its old, or, for the one being written, something else.
  write @2 (first :UInt64, data :Data) -> ();

  # Make every write answered so far outlast a loss of power.
  flush @3 () -> ();
}
