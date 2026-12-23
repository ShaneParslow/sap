@0x94a4d0f0c1d93c5e;
# What the server's end of a channel answers itself (`sap_rpc::Listener`),
# called on the connection's object 0, whatever the server serves.
#
# An object of a connection is a number, which means something only on that
# connection: the server's end keeps what each number is. The capability to
# call the connection with gives access to nothing. A client brings the
# capabilities it has, and answers bring more, and each has no more use as a
# number than as the capability.

interface Connection @0x9a51c8a53b0d7e11 {
  # The object that `capability` is to, a capability to this server, as a
  # number of the connection's. It is good for as long as the capability is: a
  # number whose capability was revoked is to nothing.
  adopt @0 (capability :Capability) -> (object :Capability);

  # A capability to `object`, a number that the server gave, to pass on to
  # others. For one that was adopted the client has it already.
  capability @1 (object :Capability) -> (capability :Capability);
}
