@0xa94e27d1c6b8f053;
# Bytes to read, however many and wherever they are: a program's image, a file. The
# store keeps some (`store.capnp`), and any program may serve others in the same way.

interface Blob {
  # How many bytes there are, and their BLAKE3 hash, empty if whoever serves them doesn't
  # say. A reader that relies on what they are hashes what it read.
  describe @0 () -> (size :UInt64, hash :Data);

  # Bytes from `offset` on: at most `length`, and as many as suit whoever serves them and
  # fit the answer. None only if there are none there, or none were asked for.
  read @1 (offset :UInt64, length :UInt64) -> (data :Data);
}
