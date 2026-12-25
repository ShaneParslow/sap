@0xa07d3e95c1f8b264;
# `SAP_BOOT=linux`: a machine whose store a Linux program uses, over the machine's virtio
# serial port (`~/src/sap-linux`). `SAP_SERIAL` is the Unix socket it is behind
# (`tools/qemu.sh`):
#
#   SAP_BOOT=linux SAP_SERIAL=target/serial.sock cargo run
#
# With `SAP_PORT=<port>` too, that port of this computer leads there by TCP.
#
# Whoever connects gets the store's top lasting account, and so all of the store
# but what is in its parts: a request of one's own would give one of those.

using Resolver = import "/system/resolver.capnp";
using Bridge = import "/programs/bridge/bridge.capnp";
using Store = import "/programs/store/store.capnp";

const store :Store.StoreBootstrap = (makeVolume = true);

const bridge :Bridge.BridgeBootstrap = (access = (anybody = void), port = 7270);

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", settingsConstant = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "store", name = "lasting")),
               (field = "state", export = (component = "store", name = "lasting", part = 1)),
               (field = "network", export = (component = "network", name = "network")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "network", program = "network", onEnd = restart),
    (name = "store", program = "store", settingsConstant = "store", onEnd = restart,
     routes = [(field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
