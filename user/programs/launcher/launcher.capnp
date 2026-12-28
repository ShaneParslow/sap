@0x99a050fe3c4c6227;
# The launcher as a component (`interfaces/system/component.capnp`): it serves
# `Launcher` (`interfaces/system/launcher.capnp`).
#
# What it starts, it pays for: the programs that run at the same time, and what the
# supervisor needs for them, have to fit its reservation.
# TODO: reserve what they need when they start, out of what whoever started the launcher
# has.
#
# A program gets a storage account as its argument `state`, if it declares that. If it, or
# one that serves it, imports a log, that is the launcher's.
# TODO: other arguments and routes, kept in the entry.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";
using Store = import "/system/store.capnp";
using Blob = import "/system/blob.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct LauncherBootstrap $Component.program("launcher")
    $Component.exports([(name = "launcher", interface = "system/launcher.capnp:Launcher")])
    $Component.finishes
    $Component.defaultLimits((memory = (reservation = 25165824, limit = 25165824),
                              priority = Component.servicePriority,
                              maxPriority = Component.servicePriority))
    $Native.parameters(()) {
  # Where the calls on its export arrive.
  endpoint @0 :UInt32 $Component.serves;
  # What it starts programs with.
  supervisor @1 :UInt32 $Component.held("supervisor");
  resolver @2 :UInt32 $Component.interface("system/resolver.capnp:Resolver");
  # Where it keeps its entries, and what its programs store.
  state @3 :UInt32 $Component.argument("system/store.capnp:StorageAccount");
  # Where it makes its programs' temporary accounts.
  temporary @5 :UInt32 $Component.argument("system/store.capnp:StorageAccount");
  # Its programs' log.
  log @4 :UInt32 $Component.interface("system/log.capnp:Log");
}

# What the root of its storage account has: the last of the entries and of the installed
# programs. Each of these is in a ref of its own that has the one before it.
struct LauncherState {
  lastEntry @0 :Store.Ref;
  lastProgram @1 :Store.Ref;
}

# A program that is installed, or is being installed. What there is of it is in an account of
# its own, `Contents` in the root of that: entries for it have the account, too, so it
# stays for as long as there are any.
struct InstalledProgram {
  hash @0 :Data;
  name @1 :Text;
  account @2 :Store.StorageAccount;
  before @3 :Store.Ref;
}

struct Contents {
  # As it was given: the program's hash is this one's.
  manifest @0 :Data;
  # Once it is complete.
  image @1 :Blob.Blob;
}

struct Entry {
  name @0 :Text;
  # Its program's name. Without `installed`, it is one of the boot image's.
  program @1 :Text;
  # The program's state, a child of the launcher's own account.
  account @2 :Store.StorageAccount;
  before @3 :Store.Ref;
  # How much the program may store for the time of a run, in bytes.
  temporary @4 :UInt64;
  # The program's settings (`interfaces/system/resolver.capnp`), if it has any.
  settings @5 :Data;
  # It was started to run until it ends, and hasn't ended: a launcher that finds this
  # when it starts, starts the program again.
  isStarted @6 :Bool;
  # An installed program: its hash, and its account (`InstalledProgram`).
  programHash @7 :Data;
  installed @8 :Store.StorageAccount;
  # The installed programs that serve it.
  uses @9 :List(Used);

  struct Used {
    hash @0 :Data;
    account @1 :Store.StorageAccount;
  }
}
