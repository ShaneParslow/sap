@0xe7a40b5f3c91d268;
# The network that the machine is plugged into: connections to and from other machines, by
# TCP over IP, as the program `network` (`user/programs/network`) serves them.
#
# An address is as IP has it: 4 bytes (IPv4).
#
# What a program connects or listens with is its own: it lasts until it is closed, and as
# long as the channel on which it was asked for. So whoever wants any needs a channel. A
# capability to one can be passed on like any other, but doesn't make it last longer.
#
# Whoever has a `Network` can talk to anybody, and listen on every port. Nobody can tell
# from what TCP carries who is at the other end, or that nobody in between changed it:
# `user/lib/secure` is for that.
# TODO: a `Network` for some addresses or ports only; UDP; IPv6; have whoever opens
# something pay for its memory, which is the program's own now.

interface Network {
  # The machine's own addresses. Waits until it has one.
  addresses @0 () -> (addresses :List(Data));

  # A connection to whoever listens on `port` of the machine with `address`. Waits until
  # there is one, and fails if that machine refuses, or doesn't answer in half a minute.
  connect @1 (address :Data, port :UInt16) -> (connection :TcpConnection);

  # Listen on `port`, which nobody else may do meanwhile.
  listen @2 (port :UInt16) -> (listener :TcpListener);

  # The addresses of the machine called `name`, as the network's name servers (DNS) say.
  # Fails if there are none.
  resolve @3 (name :Text) -> (addresses :List(Data));
}

# Bytes both ways, in order, between two programs. One call of each method may wait at a
# time.
interface TcpConnection {
  # The next bytes from the other end, as many as there are and the answer has room for.
  # Waits until there are some. None means that the other end has written its last.
  # Fails if the connection is broken.
  read @0 () -> (data :Data);

  # Send `data`. Waits until all of it is on its way: that is, not until it has arrived.
  write @1 (data :Data) -> ();

  # No more writes: the other end reads what was written, and then hears that it was the
  # last.
  endWrites @2 () -> ();

  # The same, and no more reads either: the connection is gone. What was written still
  # arrives, if the other end takes it within a minute.
  close @3 () -> ();
}

interface TcpListener {
  # The next connection that somebody else made to the port, and who. Waits until there is
  # one. A few wait to be accepted, and more are refused.
  accept @0 () -> (connection :TcpConnection, address :Data, port :UInt16);

  # Stop listening. The connections that were accepted go on.
  close @1 () -> ();
}
