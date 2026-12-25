@0xb4c86e1f7a3d2095;
# Turning a machine off, and starting it again.

# A capability to one of these is the right to do both, in one way: the
# supervisor of the machine's boot composition holds two, for the boot request to grant
# (`resolver.capnp`):
#
# - `power` has everything that runs end in good order first, as `Instance.finish` does
#   (`supervisor.capnp`): programs save what they want to keep while they still have the
#   servers they use. There is no limit to how long that takes.
# - `powerAtOnce` waits for nothing, for when something never ends.
interface Power {
  # Turn it off. That it is on its way is all that the answer says, and whoever asked may
  # be gone before it arrives.
  turnOff @0 () -> ();

  # Start it again, from its firmware on, which boots whatever it boots by default. The
  # answer says as little as `turnOff`'s, and a machine that can't do it stays off.
  restart @1 () -> ();
}
