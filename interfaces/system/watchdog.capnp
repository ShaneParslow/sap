@0xf2e29640f8ccb599;
# A watchdog: a clock on the board that resets the machine unless it is wound again in
# time, so that a machine which hangs starts again by itself.
#
# Its driver (`user/programs/allwinner-watchdog`) winds it, but only for as long as
# somebody asked for. So the machine is reset, within the board's own time (16 seconds on
# the D1),
#
# - if the kernel or the driver hangs, whatever was asked for;
# - if whoever asks doesn't do so again in time, because it hangs itself or because
#   whatever it waits for didn't happen.

interface Watchdog {
  # Don't reset the machine for the next `seconds` seconds, and then do, unless this is
  # called again before that. The last call counts, also if it asks for less than the one
  # before: 0 resets the machine now.
  #
  # Until the first call, the watchdog stays as whatever started the machine left it. A
  # driver that was started again after a failure waits for the first call again, so whoever
  # needs the machine for long calls every few seconds rather than once for all of it.
  keep @0 (seconds :UInt32) -> ();
}
