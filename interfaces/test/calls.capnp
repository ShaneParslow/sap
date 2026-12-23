@0xb7e2f4a9315c08d6;
# An interface with a method of each kind, for checking calls (`sap-rpc`):
# `peer` serves it in its `serveCalls` mode, `check` calls it.

# The badge `check` calls `peer` with.
const badge :UInt64 = 0x51;

interface Calls {
  add @0 (a :UInt32, b :UInt32) -> (sum :UInt64);

  # `text` backwards.
  reverse @1 (text :Text) -> (text :Text);

  # Take a capability, given back by `take`; at most one is kept, and a new
  # one replaces it.
  store @2 (capability :Capability) -> ();
  # Fails with nothing stored.
  take @3 () -> (capability :Capability);

  # The same capabilities the other way round.
  swap @4 (first :Capability, second :Calls) -> (first :Capability, second :Calls);

  # Fail, with this reason.
  fail @5 (reason :Text) -> ();

  # The badge of the capability called.
  whoAmI @6 () -> (badge :UInt64);

  # The server doesn't have this one.
  missing @7 () -> ();

  # The server stops once it has answered.
  stop @8 () -> ();

  # Another object of the server's: its badge is one more than this one's.
  next @9 () -> (calls :Calls);

  # The badge of the object that `calls` is to, if it is one of the server's.
  whoIs @10 (calls :Calls) -> (badge :UInt64);
}
