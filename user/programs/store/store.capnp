@0xa3545dac718d464b;
# The store as a component (`interfaces/system/component.capnp`): it serves
# the top storage account, and the objects under it on the same endpoint.
#
# A store that failed can't start again behind the same export: it would be
# empty. So its `onEnd` shouldn't be `restart`, which is what the resolver
# gives a program it adds by itself: a request names the store.
# TODO: say so in a declaration, once stores aren't the only such program.

using Component = import "/system/component.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct StoreBootstrap $Component.program("store")
    $Component.exports([(name = "store", interface = "system/store.capnp:StorageAccount",
                          takesChannels = true)])
    $Component.defaultLimits((memory = (reservation = 8388608, limit = 8388608, processBits = 20),
                              priority = 255, cnodeBits = 8, stackPages = 16)) {
  # The receive side of its export.
  endpoint @0 :UInt32 $Component.serves("store");
  # What all accounts together may hold, in bytes: less than the memory the
  # store has, as it can't answer without some.
  limit @1 :UInt64 = 4194304;
}
