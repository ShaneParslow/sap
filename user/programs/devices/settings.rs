//! What drivers get for single devices from whoever started this program (`DeviceSettings` in
//! `devices.capnp`), before what the device tree has.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use capnp::{any_pointer, struct_list};
use sap_ring::as_bytes_mut;
use sap_rt::println;

use crate::components::devices_capnp::device_settings;
use crate::device::Devices;
use crate::driver::Error;
use crate::tree::Found;

/// The settings, each a driver's bootstrap struct, by the paths of the devices.
pub struct Settings<'a>(Vec<(&'a str, any_pointer::Reader<'a>)>);

impl<'a> Settings<'a> {
    /// Those in `list`.
    pub fn new(list: struct_list::Reader<'a, device_settings::Owned>) -> capnp::Result<Self> {
        let settings = list.iter().map(|entry| {
            let device = entry.get_device()?.to_str()?;
            Ok((device, entry.get_settings()))
        });
        Ok(Settings(settings.collect::<capnp::Result<_>>()?))
    }

    /// Those of the device `found`, as a message in canonical form; empty if there are none.
    pub fn of(&self, found: &Found) -> Result<Vec<u8>, Error> {
        let path = found.node.path();
        let given = self.0.iter().find(|(device, _)| *device == path);
        let Some((_, settings)) = given.filter(|(_, settings)| !settings.is_null()) else {
            return Ok(Vec::new());
        };

        // And the root pointer.
        let words = 1 + settings.target_size()?.word_count as usize;
        let mut scratch = vec![0; words];
        let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
        let mut message = Builder::new(&mut allocator);
        message.set_root_canonical(*settings)?;
        Ok(message.get_segments_for_output()[0].to_vec())
    }

    /// Say which of them are for none of `devices`: a mistake, or another machine's.
    pub fn report_unknown(&self, devices: &Devices) {
        let paths: Vec<String> = devices
            .found()
            .iter()
            .map(|found| found.node.path())
            .collect();
        for (device, _) in &self.0 {
            if !paths.iter().any(|path| path == device) {
                println!("there are settings for {device}, which has no driver here");
            }
        }
    }
}
