@0xe1b60c2f94a7d835;
# `SAP_BOOT=session`: a launcher on the machine's first disk, which starts the programs
# that ran when the machine was turned off. A Linux program at the other end of the
# serial port gets the session (`examples/session.rs` in `~/src/sap-linux`), to add, start
# and stop programs, and to turn the machine off. A blank disk becomes the store's.

using Resolver = import "/system/resolver.capnp";
using Store = import "/programs/store/store.capnp";

const store :Store.StoreBootstrap = (makeVolume = true);

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "session", name = "session")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "session", program = "session", onEnd = restart),
    (name = "launcher", program = "launcher", onEnd = restart,
     routes = [(field = "state", export = (component = "store", name = "lasting")),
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
