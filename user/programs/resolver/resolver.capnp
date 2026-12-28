@0xcae031d778fa7e41;
# The resolver as a component (`interfaces/system/component.capnp`): it
# decides at runtime what serves what (`interfaces/system/resolver.capnp`).
# At boot it adds what the boot request wants to its supervisor's own
# composition; then it serves `Resolver` for anyone's composition.

using Component = import "/system/component.capnp";
using Native = import "/system/native.capnp";
using Resolver = import "/system/resolver.capnp";

# Its bootstrap message: every program its supervisor can start, and the
# request.
struct ResolverBootstrap $Component.program("resolver")
    $Component.exports([(name = "resolver", interface = "system/resolver.capnp:Resolver")])
    $Component.takesChannels
    $Component.defaultLimits((memory = (reservation = 4194304, limit = 4194304),
                              priority = Component.servicePriority))
    $Native.parameters((processBits = 21)) {
  programs @0 :List(Component.Manifest);
  request @1 :Resolver.Request;
  # Its capability to add components to its supervisor's own composition.
  compositions @2 :UInt32 $Component.held("compositions");
  # Where the calls on its export arrive.
  endpoint @3 :UInt32 $Component.serves;
}
