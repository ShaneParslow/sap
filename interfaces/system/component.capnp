@0x9a7949b34c8cbe16;
# How a program defines itself as a component: annotations on the struct of
# its bootstrap message, in the program's own schema
# (`user/programs/<name>/<name>.capnp`), and the manifest the build makes
# of them, which the resolver reads at runtime to decide
# what serves what (design/processes.md in sap-docs).
#
# A program's bootstrap struct holds its imports and its settings. A
# `UInt32` field annotated as an import is the index of one of the
# process's imports; any other field is a setting, which the request
# gives.
# TODO: typed capability fields say what an import is (M6); the
# annotations then stay only for what a field type can't say, and the
# resolver reads compiled schemas instead of manifests.

# This struct is the bootstrap message of the program built from the
# crate with this name.
annotation program(struct) :Text;
# The exports the program serves, all on one endpoint: `parent::export_called` in
# `sap_process` tells which one a call is for, by its place in this list.
annotation exports(struct) :List(DeclaredExport);
# The program's clients may open channels to it. It then gets calls with the
# badges of connections (`parent::CONNECTION_BADGES` in `sap_process`), which must
# give access to nothing by themselves: `sap_rpc::Listener` sees to that.
annotation takesChannels(struct) :Void;
# The program ends by itself when it is asked to: when its notification
# (`parent::NOTIFICATION` in `sap_process`) has the signal `FINISH`, it saves what it wants
# to keep, and exits. One that doesn't say so is stopped without being asked.
annotation finishes(struct) :Void;
# The limits it runs with unless the request says otherwise.
annotation defaultLimits(struct) :Limits;
# The program drives devices, and the device manager (`user/programs/devices`) starts it for
# each that it finds with one of these names:
# - "virtio:<number>", a virtio device of the kind with that number;
# - "compatible:<name>", one that the device tree says is compatible with that.
# Its bootstrap struct starts as every driver's (`DriverBootstrap` in `device.capnp`), and may
# have settings after that, which are the request's or the device tree's (`devicetree.capnp`).
# The device is what its first export serves.
annotation drives(struct) :List(Text);
# How much memory such a device may use by itself (DMA): what `Device.allocate` gives, in
# chunks of 2^n pages. It has none unless its driver declares it. It isn't the driver's own,
# which `defaultLimits` is for.
annotation deviceMemory(struct) :AccountTerms;

# On a `UInt32` field, an import: a capability to the export of another
# component with this interface ("system/log.capnp:Log");
annotation interface(field) :Text;
# the program's own endpoint, to receive the calls on its exports;
annotation serves(field) :Void;
# something its supervisor holds, by name, or "supervisor" for the
# Supervisor interface; given only if the request grants it.
annotation held(field) :Text;
# an argument: the particular capability whoever starts the program means,
# which serves this interface ("" for unchecked). The resolver never picks
# one itself: a request that doesn't give it is refused.
annotation argument(field) :Text;

# Beside `argument` or `held`: a request may leave the argument out, or not grant what is
# held. The field is then `noImport`.
annotation optional(field) :Void;
const noImport :UInt32 = 0xffffffff;

# On a `Data` field, a setting: the hash of the image of the program with this name,
# which the resolver fills in from the programs it knows.
annotation imageHash(field) :Text;
# On a `List(Manifest)` field, a setting: the manifests of all programs that drive devices,
# which the resolver fills in from those that came with the boot image.
# TODO: installed ones too, with their images.
annotation drivers(field) :Void;

# Something a component serves.
struct Export {
  # Unique within the component.
  name @0 :Text;
  # The interface it serves, by type id (the stand-in for its hash); 0
  # for unchecked.
  interface @1 :UInt64;
  # Whether it has parts, for a route to name one of (`ExportRef.part` in
  # `supervisor.capnp`). What they are is the program's to say.
  hasParts @2 :Bool;
}

# The limits a component's instances run with, which its supervisor
# enforces.
struct Limits {
  # The instance's memory account (`memory.capnp`), its
  # `process_slot::ACCOUNT`, and a child of the account that pays for it.
  # Everything the instance is made of comes from it, so ending the
  # instance is ending the account. The image of an installed program is
  # in it too while the instance starts.
  memory @0 :AccountTerms;
  # Its thread's priority and the highest it may give its own threads and what it starts:
  # neither may be above the latter's own of whoever starts it. A program with several
  # threads needs both. The highest that is ready to run on a CPU runs, and equal ones take
  # turns of 50 ms: so whatever others wait for goes above them (the constants below).
  # TODO: a scheduling context, once the kernel has them.
  priority @1 :UInt8;
  maxPriority @2 :UInt8;
}

# The priorities of what has no reason for others. A driver has the highest, or its device
# would wait for whatever computes; it does little for each interrupt. Then come programs
# that serve others, and last all others.
# Above them all are the memory manager and the supervisor (255), which they depend on.
const driverPriority :UInt8 = 250;
const servicePriority :UInt8 = 200;
const programPriority :UInt8 = 100;

struct AccountTerms {
  # In bytes: what the account is guaranteed, and what it may hold at most.
  reservation @0 :UInt64;
  limit @1 :UInt64;
}

# An export, as a program declares it: its interface by name, or "" for unchecked. The
# resolver never picks such an export itself: a request has to name it.
struct DeclaredExport {
  name @0 :Text;
  interface @1 :Text;
  hasParts @2 :Bool;
}

# What the build makes of a program's declarations. It says which image is the program's,
# so it is all there is to know about a program, whoever has the image: a program's hash
# is the BLAKE3 hash of its manifest, a message of one segment without a frame. The build
# writes that in canonical form, so that equal manifests have equal hashes.
struct Manifest {
  # The program, by crate name.
  name @0 :Text;
  # The size of its bootstrap struct, for building one: data words and
  # pointers.
  dataWords @1 :UInt16;
  pointers @2 :UInt16;
  imports @3 :List(Import);
  # Its exports, each interface by type id.
  exports @4 :List(Export);
  limits @5 :Limits;
  # `Data` fields to fill with the hash of a program's image.
  imageHashes @6 :List(HashField);
  # Whether its clients may open channels to it.
  takesChannels @7 :Bool;
  # The format of its image, by the type id of a struct, which `parameters` is. Only what
  # loads that format reads it. The build writes this for native programs (`native.capnp`).
  # TODO: the resolver finds what loads a format as it does what serves an interface.
  format @8 :UInt64;
  parameters @9 :AnyPointer;
  # Whether it ends by itself when it is asked to.
  finishes @10 :Bool;
  # The BLAKE3 hash of its image.
  imageHash @11 :Data;
  # The names of the devices it drives.
  drives @12 :List(Text);
  # `List(Manifest)` fields to fill with the programs that drive devices, by their pointer
  # indexes in the struct.
  driverLists @13 :List(UInt16);
  # `Data` fields to fill from the device tree, for a program that drives devices.
  properties @14 :List(PropertyField);
  # For a program that drives devices, the memory that a device may use by itself.
  deviceMemory @15 :AccountTerms;
}

struct HashField {
  # The field's pointer index in the struct.
  pointer @0 :UInt16;
  program @1 :Text;
}

struct PropertyField {
  # The field's pointer index in the struct.
  pointer @0 :UInt16;
  # The name of the device's property.
  property @1 :Text;
}

struct Import {
  # The field, by name, and where its `UInt32` is: the offset in the
  # struct's data section, in `UInt32`s.
  field @0 :Text;
  offset @1 :UInt32;
  union {
    # An interface, by type id (the stand-in for its hash).
    interface @2 :UInt64;
    serves @3 :Void;
    held @4 :Text;
    # An argument, by its interface's type id; 0 for unchecked.
    argument @5 :UInt64;
  }
  # Whether a request may leave the argument out, or not grant what is held.
  isOptional @6 :Bool;
}
