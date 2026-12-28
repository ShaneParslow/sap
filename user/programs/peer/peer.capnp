@0xce825fb9d5bed94e;
# `peer` as a component (`interfaces/system/component.capnp`): the test
# program `check` starts in processes of its own, and, in its `restartable`
# mode, a service for checking restart (`interfaces/test/restartable.capnp`).
# TODO: capability fields once RPC brings capability tables (M6).

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";

# Its bootstrap message. A capability is the index of one of its imports.
struct PeerBootstrap $Component.program("peer")
    $Component.exports([(name = "service", interface = "test/restartable.capnp:Restartable")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 2097152, limit = 2097152),
                              priority = Component.programPriority))
    $Native.parameters((cnodeBits = 6, stackPages = 4)) {
  # For `call`, the endpoint to call its parent on; for the channel modes,
  # the endpoint page transfers arrive on; for `restartable`, the endpoint
  # it serves.
  endpoint @0 :UInt32 $Component.serves;

  # What it does; by default, as a component, it serves `Restartable`.
  mode :union {
    # Serve `Restartable` on `endpoint`, its export. Its reply object is
    # made from its memory account.
    restartable @1 :Void;
    # A call to its parent over `endpoint`, then a read of the parent's
    # memory.
    call @2 :Void;
    # The channel modes, over `channel`.
    echoWords @3 :Void;
    serveEcho @4 :Void;
    misbehave @5 :Void;
    sumBytes @6 :Void;
    # Exit with this code.
    exit @7 :UInt32;
    # Read address 0, which faults.
    crash @8 :Void;
    # Over `channel`: echo messages of any length as they are; exchange one
    # much longer than the ring with its parent, both sending at once;
    # answer the first message, then fault; answer calls on `endpoint`, with
    # their words or with the message that waits in the channel.
    echoMessages @13 :Void;
    exchange @14 :Void;
    answerThenCrash @15 :Void;
    answerCalls @16 :Void;
    # Serve `Calls` (`interfaces/test/calls.capnp`) on `endpoint`, with the
    # reply object of `channel`.
    serveCalls @19 :Void;
    # As a component: serve `Calls` on `endpoint`, its export, to clients that
    # may open channels (`sap_rt::channels`), and fail when asked to stop.
    serveOpened @20 :Void;
    # As a component whose `endpoint` calls the log: open a channel to it,
    # write there, and fault while the log has yet to answer. Without a
    # channel it exits instead.
    openAndCrash @21 :Void;
    # As a component: accept the channels its clients open on `endpoint`, its
    # export, and let go of none until any other call, which it fails at.
    keepChannels @22 :Void;
    # As a component: open a channel to the server `endpoint` calls, and exit
    # with it open. Exits with 1 if it gets none.
    openAndExit @23 :Void;
    # As a component whose `endpoint` calls `Calls`: open a channel to it and call it
    # on that, then call the next import, which never answers. Without a channel it
    # exits instead.
    openAndStay @26 :Void;
    # As a component whose `endpoint` is the Supervisor interface: start what
    # this describes, a message that is a `Component`, wait for it to end, and exit.
    startAndExit @24 :Data;
    # The same, but fail at once instead of waiting: exit with 3.
    startAndFail @29 :Data;
    # As a component that finishes: once it is asked to, call `Restartable.count` on
    # `endpoint`, and exit with 5 if that is answered, or else with 1.
    callWhenAsked @30 :Void;
    # The same, but fault then.
    crashWhenAsked @31 :Void;
    # As a component: answer each call with the number of the export it is for, as
    # the label.
    tellExports @25 :Void;
    # As a component: serve `Calls` on `endpoint`, its export, and call the objects it
    # is given, and `remote`, to answer (`others.rs`).
    askOthers @27 :Void;
    # As a component: serve `Gate` (`interfaces/test/gate.capnp`) on `endpoint`, its
    # export, by itself, or with the answers of the one that the next import calls
    # (`gates.rs`).
    serveGate @32 :Void;
    relayGate @33 :Void;
  }

  # For the channel modes: two rings of `dataPages` data pages each, this
  # process's notification, its parent's doorbell, and a reply object to
  # answer page transfers with.
  channel :group {
    dataPages @9 :UInt32;
    notification @10 :UInt32;
    doorbell @11 :UInt32;
    reply @12 :UInt32;
    # The CNodes its capabilities travel through: the one this process takes
    # them from, and the one it may only put them into.
    takeFrom @17 :UInt32;
    putInto @18 :UInt32;
  }

  # For `askOthers`: an object of another machine's, which serves `Calls`.
  remote @28 :UInt32 $Component.argument("") $Component.optional;
}
