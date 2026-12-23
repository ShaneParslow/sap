@0xc4d2a86f13b7e059;
# `SAP_BOOT=disk`: what is kept on a disk. `tally` counts how often it has run, and
# its state is the store's top account, on the machine's first disk: each boot
# with the same disk counts one more. A blank disk becomes the store's.

using Resolver = import "/system/resolver.capnp";
using Store = import "/programs/store/store.capnp";
using Tally = import "/programs/tally/tally.capnp";

const store :Store.StoreBootstrap = (makeVolume = true);
const tally :Tally.TallyBootstrap = (isQuiet = true);

const request :Resolver.Request = (
  components = [
    (name = "tally", program = "tally", settingsConstant = "tally", onEnd = endComposition,
     routes = [(field = "state", export = (component = "store", name = "lasting")),
               (field = "temporary", export = (component = "store", name = "temporary"))]),
    (name = "store", program = "store", settingsConstant = "store", onEnd = restart,
     routes = [(field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "tally", held = "endComposition"),
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
