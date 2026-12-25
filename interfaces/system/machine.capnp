@0xb7e2c94d1f0a6835;
# The machine: everything about its devices, as one capability. It is a CNode
# that the root task fills from what the kernel hands over at boot, and the
# supervisor holds as "machine", for the device manager
# (`user/programs/devices`) alone.
#
# Whoever has it can use every device, and through one that writes to memory by
# itself (DMA), all of memory: nothing limits which addresses a device uses.
# TODO: limit them, on machines with an IOMMU.
#
# What is made from the capabilities in it can be taken back by revoking them
# there, so a device manager that starts again finds the machine as new.

# log2 of its slots.
const slotBits :UInt8 = 8;

# The interrupt control capability, which makes the handlers of the machine's
# interrupt lines.
const interruptControl :UInt32 = 1;

# Untyped RAM for the memory that devices read and write by themselves, and
# log2 of its size. It never goes back to the memory manager, since a device
# whose driver is gone may still write to it.
const dmaMemory :UInt32 = 2;
const dmaMemoryBits :UInt8 = 18;

# The firmware's description of the machine, a flattened device tree: the
# read-only frames that hold it, in consecutive slots from this one, up to the
# first empty slot. It starts at the start of the first.
const deviceTree :UInt32 = 16;

# Device memory, untyped, in consecutive slots from this one, up to the first
# empty slot: every physical address that isn't RAM or a device of the kernel's.
const deviceMemory :UInt32 = 64;
