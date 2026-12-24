@0xa07d3e95c1f8b264;
# `SAP_BOOT=linux`: a machine whose store a Linux program uses, over the machine's virtio
# serial port (`~/src/sap-linux`). `SAP_SERIAL` is the Unix socket it is behind
# (`tools/qemu.sh`):
#
#   SAP_BOOT=linux SAP_SERIAL=target/serial.sock cargo run
#
# Whoever opens the socket gets the store's top lasting account, and so all of the
# store: a request of one's own would give an account under it.

using Resolver = import "/system/resolver.capnp";
using Store = import "/programs/store/store.capnp";

const store :Store.StoreBootstrap = (makeVolume = true);

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "store", name = "lasting")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "store", program = "store", settingsConstant = "store", onEnd = restart,
     routes = [(field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
