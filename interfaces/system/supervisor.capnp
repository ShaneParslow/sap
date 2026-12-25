@0xd5a1c4e2f03b7a96;
# Compositions: what a supervisor runs (design/processes.md in sap-docs).
# A supervisor starts processes and enforces limits on them; a composition
# is the desired state it enacts. Where a composition comes from (the root
# task, a device-tree enumerator, a resolver over declared imports) is a
# separate component's job; the supervisor only checks it against what it
# holds and carries it out.
#
# A capability is named by what the supervisor holds, not by a slot: the
# supervisor keeps a table of named capabilities ("asidPool") and routes
# from it, or by the export of a component it runs.
#
# Exports belong to the supervisor: it makes one endpoint for all exports of a
# component when it enacts the composition, before anything starts, gives the
# component the receive side and each client a capability badged for that client
# and the export. The endpoint outlives the server's instance.
#
# Components also start at runtime, through the Supervisor interface, for
# a caller that pays for them: one (`Supervisor.start`) or a whole
# composition (`Supervisor.compose`), which the resolver can fill. Such an
# instance is named after its caller ("check/helper") and ends with it.
# TODO: lazy start (M7).

using Limits = import "component.capnp".Limits;
using Export = import "component.capnp".Export;
using StartFailure = import "loader.capnp".StartFailure;

struct Composition {
  components @0 :List(Component);
}

struct Component {
  # Unique within the composition; used in logs and, later, routes.
  name @0 :Text;
  # The BLAKE3 hash of the program's image, and where that is read from each time the
  # component starts: a `Blob` (`blob.capnp`), whose server takes channels. Nothing else
  # than what has the hash is started, so it needn't be trusted. The component's memory
  # account needs room for the image besides the process until the process is made. Without
  # a source, the image is one of those that came with the machine's boot image.
  imageHash @1 :Data;
  image @11 :Route;
  # The program's bootstrap message: a single-segment Cap'n Proto message
  # whose root is its imports struct, naming imports by index in `imports`.
  bootstrap @2 :Data;
  # The capabilities the instance gets as its imports, in order.
  imports @3 :List(Route);
  limits @4 :Limits;
  # What the supervisor does when the instance ends.
  onEnd @5 :OnEnd;
  # What the component serves, for routes to name: at most
  # `sap_process::parent::MAX_EXPORTS`.
  exports @6 :List(Export);
  # Whether its clients may open channels to it (`component.capnp`).
  takesChannels @7 :Bool;
  # The format of the program's image, and what is for its loader alone, as in
  # `component.capnp`'s `Manifest`: at most 32 words.
  format @8 :UInt64;
  parameters @9 :AnyPointer;
  # Whether it ends by itself when it is asked to (`component.capnp`).
  finishes @10 :Bool;
}

# Where one import comes from.
struct Route {
  union {
    # A capability in the supervisor's table.
    held @0 :Held;
    # A capability to call another component's export, badged for this
    # component: the server can ask the supervisor which component a
    # badge is (`sap_process::parent::CLIENT`).
    client @1 :ExportRef;
    # The endpoint this component serves its exports on: a capability with all
    # rights, to receive on and to mint capabilities to it from, with
    # badges below `sap_process::parent::ROUTE_BADGES`.
    serve @2 :Void;
    # For a component started through `Supervisor.start`: the capability
    # passed in that call with this index.
    passed @3 :UInt32;
    # This supervisor's Supervisor interface, as this component.
    supervisor @4 :Void;
  }
}

struct Held {
  name @0 :Text;
  # Moved (the supervisor gives its capability up) or copied with all
  # its rights.
  move @1 :Bool;
}

struct ExportRef {
  component @0 :Text;
  name @1 :Text;
  # The interface the importer expects; 0 for unchecked. The supervisor
  # refuses a route whose export serves another.
  interface @2 :UInt64;
  # Which part of the export, if it has any (`Export.hasParts` in `component.capnp`): the
  # server sees it in the client's badge (`sap_process::parent::part_called`). 0 is all of
  # it.
  part @3 :UInt16;
}

enum OnEnd {
  # Destroy the instance and forget it.
  forget @0;
  # End the composition it belongs to, as it ended: every other member is
  # stopped, and whoever waits for the composition hears this member's end. In one that is
  # finishing (`Instance.finish`), the others end in good order first.
  # In the supervisor's own composition this ends the supervisor, which
  # exits with 0 if the instance did, and needs a grant.
  endComposition @1;
  # If it failed (faulted, or exited with a code other than 0), start it
  # again in the same memory, emptied, serving the same exports; if it
  # exited with 0, forget it. If it fails within a second of starting, and
  # again, it is started again after a while, longer each time, and after a few
  # times, or about a second and a half, not any more. Its routes can't move
  # capabilities.
  restart @2;
}

# Starting components at runtime. A component whose description is too long for a call
# through the kernel goes on a channel, which any capability to the supervisor opens
# (`sap_rt::channels`).
interface Supervisor {
  # Start `component`, as its caller's: named "caller/name" (unique while
  # it runs), its memory a child of its caller's account (the caller pays,
  # for its exports' endpoints too), ended when its caller ends. Its
  # routes may be `passed` capabilities, exports the caller imports itself
  # (re-badged for it), its own endpoint, and `supervisor`; never what the
  # supervisor holds. Its end is `forget` or `restart`.
  # `exports` has a capability to call each of its exports, in the component's order.
  # Fails if the request is malformed or has a route it may not have. Overloaded: it
  # takes more than the account has. Answered before the component runs: one whose program
  # can't be started has ended (`End.notStarted`).
  start @0 (component :Component, passed :List(Cap))
      -> (instance :Instance, exports :List(Cap));

  # A new, empty composition of the caller's, to add components to through
  # `compositions` and start with its `enact`; `instance` is the whole
  # composition. Its members are named "caller/name", paid from children of
  # its account, and may have the routes `start` allows, and also each
  # other's exports (an `ExportRef` naming a member by its name in the
  # composition); never what the supervisor holds. It ends when a member
  # whose end is `endComposition` ends, when every member has ended for
  # good, by `Instance.stop`, or with its caller; what still runs is
  # stopped.
  compose @1 (passed :List(Cap))
      -> (compositions :Compositions, instance :Instance);
}

# One capability of a list (capnpc-rust has no `List(Capability)`).
struct Cap {
  capability @0 :Capability;
}

# An instance started by `start`, or a composition made by `compose`.
interface Instance {
  # Wait for it to end for good (a restart isn't an end). Once
  # answered, the handle stops working. One waiter at a time: a second
  # `wait` while one is pending fails, and so does one started on a channel without
  # waiting for its answer.
  wait @0 () -> (end :End);

  # Stop it, for good. Stopping one that has ended does nothing. It may take a moment
  # until its memory is back, which `wait` waits for.
  stop @1 () -> ();

  # Have it end in good order, for good. A program that says it can (`Component.finishes`)
  # is asked to: it saves what it wants to keep, and exits. Any other is stopped. In a
  # composition, those that use a member's exports end before that member (in a circle, the
  # first one added does), and what was added and not started never is. Answered at once:
  # `wait` says when and how it ended. There is no limit to how long it
  # takes; whoever has waited long enough has `stop`.
  finish @2 () -> ();
}

struct End {
  union {
    # It exited with this code.
    exited @0 :UInt64;
    # It faulted with this label (`sap_abi::fault`), and wasn't restarted.
    faulted @1 :UInt64;
    # `Instance.stop`, or its caller ended.
    stopped @2 :Void;
    # It never ran, and isn't started again.
    notStarted @3 :StartFailure;
  }
}

# Adding components to a composition at runtime. Components are added one
# call each, on a channel if they are long, each one's exports made as it is
# added, and started together by `enact`, so a client added before its server
# still reaches it.
#
# The supervisor's own composition has one, which the supervisor holds as
# "compositions", for the resolver: its components are the supervisor's, paid from its account
# and named as given, and a route to something the supervisor holds (or
# `supervisor`, or the end `endComposition`) needs a grant for that
# component, which the supervisor's own trusted configuration gives, never
# the caller. A composition made by `Supervisor.compose` has its own, with
# its caller's authority instead (`compose`).
#
# TODO: capabilities to call the members' exports, for whoever adds them.
# TODO: reconcile: stop and replace what a new composition drops or
# changes (design/processes.md).
interface Compositions {
  # Fails if it is malformed, its name is in use, an export is declared twice, or a
  # route isn't granted.
  add @0 (component :Component) -> ();
  # Start everything added since the last `enact`, in the order added.
  # Fails as the first that can't be started does; what started before it keeps running.
  # Whether they do run shows later, as with `Supervisor.start`.
  enact @1 () -> ();
}
