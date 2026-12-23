@0xd5e69bfc58943875;
# The resolver: given the programs it may run and a request naming what
# to run, it finds whatever serves what the wanted components import and
# adds the result to a composition (`supervisor.capnp`)
# (design/processes.md in sap-docs).

using Supervisor = import "supervisor.capnp";
using Component = import "component.capnp";

# Calls follow the convention in `README.md`; the reply's label is a
# `Status`.
interface Resolver {
  # Plan what `request` wants and add it all to `compositions`, unstarted:
  # whoever holds `compositions` enacts it. The resolver keeps nothing of
  # the call: its authority is the capability passed, and the request's
  # grants mean nothing to a composition that isn't the supervisor's own.
  # Capabilities in: `compositions`.
  # Status: `badRequest` (malformed, a `compositions` that isn't of the
  # resolver's own supervisor, settings that aren't a canonical
  # message of the program's struct, or an argument left out),
  # `noSuchProgram`, `unresolved` (an
  # import nothing, or more than one thing, serves), `refused` (the
  # composition refused a component; nothing after it was added).
  resolve @0 (request :Request, compositions :Supervisor.Compositions) -> ();
}

enum Status {
  ok @0;
  badRequest @1;
  noSuchProgram @2;
  unresolved @3;
  refused @4;
}

# What to run: the components named here, and whatever serves what they
# import, which the resolver finds.
struct Request {
  components @0 :List(Wanted);
  # Authority of the supervisor's that a component may have: a held route
  # it declares, only if granted here. Only the supervisor's own
  # composition reads them, from the boot request.
  grants @1 :List(Grant);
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

# A program the resolver may run: its image's BLAKE3 hash and its manifest.
struct CatalogEntry {
  hash @0 :Data;
  manifest @1 :Component.Manifest;
}
