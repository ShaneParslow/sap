@0xf0a7c25d9b316e48;
# A session: what somebody who uses the machine may have of it, as one capability. The boot
# request decides what that is (`resolver.capnp`), by what it gives the program that serves
# this.
#
# TODO: who that somebody is.

using Launcher = import "launcher.capnp".Launcher;
using Power = import "power.capnp".Power;

interface Session {
  # What starts, stops and installs programs.
  launcher @0 () -> (launcher :Launcher);

  # To turn the machine off or start it again, in good order, or at once. Fails if that
  # isn't this session's to do.
  power @1 () -> (power :Power);
  powerAtOnce @2 () -> (power :Power);
}
