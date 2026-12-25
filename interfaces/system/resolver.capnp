@0xd5e69bfc58943875;
# The resolver: given the programs it may run and a request naming what
# to run, it finds whatever serves what the wanted components import and
# adds the result to a composition (`supervisor.capnp`)
# (design/processes.md in sap-docs).

using Supervisor = import "supervisor.capnp";
using Component = import "component.capnp";

interface Resolver {
  # Plan what `request` wants, from `programs` and those that came with the machine's boot
  # image, and add it all to `compositions`, unstarted:
  # whoever holds `compositions` enacts it. The resolver keeps nothing of
  # the call: its authority is the capability passed, and the request's
  # grants mean nothing to a composition that isn't the supervisor's own.
  # Fails if the request is malformed, `compositions` isn't of the resolver's own
  # supervisor, there is no such program, settings aren't a canonical message of the
  # program's struct, an argument is left out, nothing or more than one thing serves
  # an import, or the composition refuses a component: nothing after that one was
  # added. The exception says which.
  #
  # Of two programs with the same name, or that serve the same interface, one of
  # `programs` goes before one that came with the boot image. One with an argument that
  # can't be left out serves only what the request names it for, as a driver does, whose
  # device is one. Whoever calls answers for what the manifests say: the resolver doesn't
  # know where they are from.
  resolve @0 (request :Request, compositions :Supervisor.Compositions,
              programs :List(CatalogEntry)) -> ();
}

# What to run: the components named here, and whatever serves what they
# import, which the resolver finds.
struct Request {
  components @0 :List(Wanted);
  # Authority of the supervisor's that a component may have: a held route
  # it declares, only if granted here. Only the supervisor's own
  # composition reads them, from the boot request.
  grants @1 :List(Grant);
  # Exports outside the composition for whatever component imports their interface, rather
  # than an instance of the composition's own. They go before the programs of the boot
  # image, but after those that the call brings and what else is in the composition.
  available @2 :List(Available);
}

# Export `name` of `component`, which runs already.
struct Available {
  interface @0 :UInt64;
  component @1 :Text;
  name @2 :Text;
}

struct Wanted {
  # The instance's name, and its program's, a crate name.
  name @0 :Text;
  program @1 :Text;
  # Its settings: a canonical single-segment message of its program's
  # bootstrap struct, without imports (the resolver writes those); empty
  # for none. A request file names a constant of the struct's type in the
  # same file instead (`settingsConstant`), which the build evaluates
  # into this.
  settings @2 :Data;
  onEnd @3 :Supervisor.OnEnd;
  settingsConstant @4 :Text;
  # Its arguments, which only the request can give, and imports bound by
  # hand rather than by the resolver: to an export that isn't planned (one
  # the composition's caller has, or a component already running), or to
  # choose among several.
  routes @5 :List(Binding);
}

# What import `field` of a wanted component is.
struct Binding {
  field @0 :Text;
  union {
    # Export `name` of `component`: one of the request's components, or
    # else one outside it.
    export :group {
      component @1 :Text;
      name @2 :Text;
      # Which part of it, for an export that has parts (`ExportRef.part`).
      part @5 :UInt16;
    }
    # The capability with this index among those its caller passed when it
    # made the composition (`Supervisor.compose`). The resolver only names
    # it, and never holds it.
    # TODO: check it against the declared interface, once a capability
    # says what it serves (M6).
    passed @3 :UInt32;
  }
  # Leave this out if the program has no such import, instead of refusing the
  # request: for whoever offers a program more than each of them wants.
  ifDeclared @4 :Bool;
}

struct Grant {
  component @0 :Text;
  held @1 :Text;
}

# A program that didn't come with the boot image. Several of them are a catalog.
struct CatalogEntry {
  manifest @0 :Component.Manifest;
  # Its image, a `Blob` (`blob.capnp`): the capability with this index among those passed
  # for the composition, as in `Binding`.
  image @1 :UInt32;
}
