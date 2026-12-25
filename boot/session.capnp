@0xe1b60c2f94a7d835;
# `SAP_BOOT=session`: a launcher on the machine's first disk, which starts the programs
# that ran when the machine was turned off. A Linux program at the other end of the
# serial port gets the session (`examples/session.rs` in `~/src/sap-linux`), to add, start
# and stop programs, and to turn the machine off: the first one that connects is the
# machine's owner, and no other gets it from then on. The owner may also connect by TCP, to
# port 7270 (`SAP_PORT` in `tools/qemu.sh`). A blank disk becomes the store's.

using Resolver = import "/system/resolver.capnp";
using Bridge = import "/programs/bridge/bridge.capnp";
using Store = import "/programs/store/store.capnp";

const store :Store.StoreBootstrap = (makeVolume = true);

const bridge :Bridge.BridgeBootstrap = (access = (owner = void), port = 7270);

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", settingsConstant = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "session", name = "session")),
               (field = "state", export = (component = "store", name = "lasting", part = 2)),
               (field = "network", export = (component = "network", name = "network")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "network", program = "network", onEnd = restart),
    (name = "session", program = "session", onEnd = restart),
    (name = "launcher", program = "launcher", onEnd = restart,
     routes = [(field = "state", export = (component = "store", name = "lasting", part = 1)),
               (field = "temporary", export = (component = "store", name = "temporary")),
               (field = "resolver", export = (component = "resolver", name = "resolver"))]),
    (name = "store", program = "store", settingsConstant = "store", onEnd = restart,
     routes = [(field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "launcher", held = "supervisor"),
    (component = "session", held = "power"),
    (component = "session", held = "powerAtOnce"),
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
