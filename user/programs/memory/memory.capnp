@0xa18b2803561be703;
# The memory manager's bootstrap message. It isn't a component: every
# component's memory comes from it, so the root task starts it before the
# supervisor. It serves memory accounts (`interfaces/system/memory.capnp`)
# from the machine's RAM.

# A capability is the index of one of its imports.
struct MemoryBootstrap {
  # The receive side of the endpoint it serves accounts on, with all
  # rights: it mints the accounts' capabilities from it.
  endpoint @0 :UInt32;
  # The first of the untyped regions of RAM it manages, which run to the end
  # of its imports. Each one's size and address come from identifying it.
  ram @1 :UInt32;
}
