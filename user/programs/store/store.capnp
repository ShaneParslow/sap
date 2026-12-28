@0xa3545dac718d464b;
# The store as a component (`interfaces/system/component.capnp`): it serves
# its two top storage accounts, and the objects under them on the same endpoint.
#
# Each of the two exports has parts: part n of it is an account of its own under the top
# one, with that one's limit, which is there from the first call on, and as long as the top
# one. A request gives each component that keeps something a part, or one of them the whole.
# TODO: ending one that no request names any more.
#
# Without a disk, everything is in its memory, and a store that failed can't start
# again behind the same export: it would be empty. So its `onEnd` shouldn't be
# `restart` then, which is what the resolver gives a program it adds by itself: a
# request names the store. One with a disk starts again as it was last saved.
# TODO: say so in a declaration, once stores aren't the only such program.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct StoreBootstrap $Component.program("store")
    $Component.exports([(name = "lasting", interface = "system/store.capnp:StorageAccount",
                          hasParts = true),
                         (name = "temporary", interface = "system/store.capnp:StorageAccount",
                          hasParts = true)])
    $Component.takesChannels
    $Component.finishes
    $Component.defaultLimits((memory = (reservation = 8388608, limit = 8388608),
                              priority = Component.servicePriority))
    $Native.parameters(()) {
  # Where the calls on its exports arrive.
  endpoint @0 :UInt32 $Component.serves;
  # What all lasting accounts together may hold, in bytes: with the temporary
  # ones, less than the memory the store has, as it can't answer without some.
  # On a disk, also no more than an eighth of it.
  limit @1 :UInt64 = 4194304;
  # The machine's disks. The store keeps what is lasting on the first one that has a
  # volume (`user/lib/volume`), which must be no other store's as well.
  # TODO: have the disk that is meant as the argument, once disks have names.
  devices @2 :UInt32 $Component.argument("system/devices.capnp:Devices") $Component.optional;
  # Make a volume on the first disk that is blank, if none has one. A disk with
  # anything else on it is left alone.
  makeVolume @3 :Bool;
  log @4 :UInt32 $Component.interface("system/log.capnp:Log");
  # What all temporary accounts together may hold, in bytes.
  temporaryLimit @5 :UInt64 = 1048576;
}
