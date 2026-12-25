@0xd2f3a7c1e90b4586;
# Native programs: static, position-independent ELF executables for the machine, each in
# a process of its own. This is what `user/programs/loader` starts.

# What the loader needs to know about a program (`Manifest.parameters` in
# `component.capnp`). Its id is the id of the format.
struct Native @0xe8b14c6f27d09a35 {
  # log2 of the memory that the process is built from, in bytes: its image, CNode, stack
  # and page tables, and 64 bytes for each of these. It comes from the component's account.
  processBits @0 :UInt8 = 20;
  # log2 of the slots of its CNode, which the program can add to.
  cnodeBits @1 :UInt8 = 8;
  # The size of its stack.
  stackPages @2 :UInt16 = 16;
}

# On the struct of a program's bootstrap message, like the declarations in
# `component.capnp`: the program is native.
annotation parameters(struct) :Native;
