@0xd1c6a7e80f3b5294;
# `SAP_BOOT=linux-objects`: a machine for checking calls between it and a Linux program
# in both directions (`tests/objects.rs` in `~/src/sap-linux`), over the machine's virtio
# serial port, as with `SAP_BOOT=linux`. Whoever opens the port gets `peer`, which calls
# the objects it is given.

using Resolver = import "/system/resolver.capnp";
using Bridge = import "/programs/bridge/bridge.capnp";
using Peer = import "/programs/peer/peer.capnp";

const peer :Peer.PeerBootstrap = (mode = (askOthers = void));

const bridge :Bridge.BridgeBootstrap = (access = (anybody = void));

const request :Resolver.Request = (
  components = [
    (name = "bridge", program = "bridge", settingsConstant = "bridge", onEnd = restart,
     routes = [(field = "object", export = (component = "peer", name = "service")),
               (field = "devices", export = (component = "devices", name = "devices"))]),
    (name = "peer", program = "peer", settingsConstant = "peer", onEnd = restart,
     routes = [(field = "remote", export = (component = "bridge", name = "remote"))]),
    (name = "devices", program = "devices", onEnd = restart),
  ],
  grants = [
    (component = "devices", held = "machine"),
    (component = "devices", held = "supervisor"),
  ],
);
