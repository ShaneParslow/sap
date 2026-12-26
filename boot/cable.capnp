@0x8f3a6bd19c04e275;
# `SAP_BOOT=cable`: as `linux`, for a board whose Ethernet port has a cable straight to a
# computer, where nobody gives out addresses. The board has 10.77.0.2 and the computer has to
# have another in 10.77.0.0/24. From there, a Linux program (`~/src/sap-linux`) uses the
# board's store at 10.77.0.2:7270, by TCP:
#
#   SAP_BOOT=cable tools/board/dongshanpi/build.sh && tools/board/dongshanpi/run.py
#
# The store is in memory only, so the machine has another key each time it starts.

using Resolver = import "/system/resolver.capnp";
using Bridge = import "/programs/bridge/bridge.capnp";
using Network = import "/programs/network/network.capnp";

const network :Network.NetworkBootstrap = (address = "10.77.0.2/24");

const bridge :Bridge.BridgeBootstrap = (access = (anybody = void), port = 7270);

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", settingsConstant = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "store", name = "lasting")),
               (field = "network", export = (component = "network", name = "network")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "network", program = "network", settingsConstant = "network", onEnd = restart),
    (name = "store", program = "store", onEnd = restart),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
