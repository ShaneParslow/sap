@0xc3a9e15f7d2b8064;
# A server that answers calls later, for checking that (`sap_rpc::Waiting`): `peer` serves
# it in its `serveGate` mode, and in `relayGate` by asking another one.

interface Gate {
  # Wait until the gate lets this call through, and answer with `size` bytes, each
  # `number`. Calls go through in the order they came, but one whose client has no room for
  # its answer lets others by.
  pass @0 (number :UInt8, size :UInt32) -> (data :Data);

  # Let `count` more calls through, those that wait or that are yet to come. Says how many
  # waited before that.
  open @1 (count :UInt32) -> (waiting :UInt32);
}
