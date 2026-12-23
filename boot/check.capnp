@0xbf27122c15ed85a9;
# The default boot request (`SAP_BOOT=check`): the runtime and service
# checks, a service for them to restart, a server that keeps channels, and a
# store.
# The resolver adds what else they import (the log); the resolver itself is
# the supervisor's own.

using Resolver = import "/system/resolver.capnp";
using Peer = import "/programs/peer/peer.capnp";

const restartable :Peer.PeerBootstrap = (mode = (restartable = void));
const keeper :Peer.PeerBootstrap = (mode = (keepChannels = void));

const request :Resolver.Request = (
  components = [
    (name = "check", program = "check", onEnd = endComposition,
     routes = [(field = "resolver", export = (component = "resolver", name = "resolver")),
               (field = "restartable", export = (component = "restartable", name = "service")),
               (field = "keeper", export = (component = "keeper", name = "service"))]),
    (name = "restartable", program = "peer", settingsConstant = "restartable", onEnd = restart),
    (name = "keeper", program = "peer", settingsConstant = "keeper", onEnd = restart),
    (name = "store", program = "store", onEnd = endComposition),
  ],
  grants = [
    (component = "check", held = "asidPool"),
    (component = "check", held = "supervisor"),
    (component = "check", held = "endComposition"),
    (component = "check", held = "memoryStatus"),
    (component = "check", held = "machine"),
    (component = "store", held = "endComposition"),
  ],
);
