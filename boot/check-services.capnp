@0xe2ce02a1e0f35b7c;
# `SAP_BOOT=check-services`: of what `boot/check.capnp` checks, only the store, the
# launcher, disks and memory accounts, and attacks on all of it.
# For a board whose watchdog doesn't allow for all of it in one boot.

using Resolver = import "/system/resolver.capnp";
using Peer = import "/programs/peer/peer.capnp";
using Check = import "/programs/check/check.capnp";

const check :Check.CheckBootstrap = (part = services);
const restartable :Peer.PeerBootstrap = (mode = (restartable = void));
const keeper :Peer.PeerBootstrap = (mode = (keepChannels = void));

const request :Resolver.Request = (
  components = [
    (name = "check", program = "check", settingsConstant = "check", onEnd = endComposition,
     routes = [(field = "resolver", export = (component = "resolver", name = "resolver")),
               (field = "restartable", export = (component = "restartable", name = "service")),
               (field = "keeper", export = (component = "keeper", name = "service"))]),
    (name = "restartable", program = "peer", settingsConstant = "restartable", onEnd = restart),
    (name = "keeper", program = "peer", settingsConstant = "keeper", onEnd = restart),
  ],
  grants = [
    (component = "check", held = "asidPool"),
    (component = "check", held = "supervisor"),
    (component = "check", held = "endComposition"),
    (component = "check", held = "memoryStatus"),
    (component = "check", held = "machine"),
  ],
);
