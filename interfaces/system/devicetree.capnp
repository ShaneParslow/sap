@0xb7b96870e94a684c;
# Where a device tree has what a driver has as a setting. Drivers know nothing of device trees:
# each setting is a field of the driver's bootstrap struct (`component.capnp`), and whoever
# starts the driver (`user/programs/devices`) fills it in. So a driver is the same on a machine
# that describes its devices in another way, or not at all.

# On a `Data` field of a program that drives devices (`drives` in `component.capnp`): the
# device's property with this name, as it is in the device tree. The field stays empty if there
# is none. What the request has for the device goes before it (`DeviceSettings` in
# `user/programs/devices/devices.capnp`).
# TODO: numbers and texts, for a driver that has such a setting.
annotation property(field) :Text;
