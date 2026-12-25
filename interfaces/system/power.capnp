@0xb4c86e1f7a3d2095;
# Turning a machine off.

# A capability to one of these is the right to turn the machine off, one way: the
# supervisor of the machine's boot composition holds two, for the boot request to grant
# (`resolver.capnp`):
#
# - `power` has everything that runs end in good order first, as `Instance.finish` does
#   (`supervisor.capnp`): programs save what they want to keep while they still have the
#   servers they use. There is no limit to how long that takes.
# - `powerAtOnce` waits for nothing, for when something never ends.
#
# TODO: starting the machine again.
interface Power {
  # Turn it off. That it is on its way is all that the answer says, and whoever asked may
  # be gone before it arrives.
  turnOff @0 () -> ();
}
