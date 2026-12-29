//! The rules, on small device trees that the tests write themselves (`Writer`).

use fdt::Fdt;

use crate::{Error, Node, Reach, Registers, nodes};

/// Writes a device tree in its binary format.
#[derive(Default)]
struct Writer {
    structure: Vec<u8>,
    strings: Vec<u8>,
}

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const END: u32 = 9;

impl Writer {
    fn word(&mut self, word: u32) {
        self.structure.extend(word.to_be_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.structure.extend(bytes);
        let padded = self.structure.len().next_multiple_of(4);
        self.structure.resize(padded, 0);
    }

    /// A node, with what `inside` writes in it: its properties, then its nodes.
    fn node(&mut self, name: &str, inside: impl FnOnce(&mut Self)) {
        self.word(BEGIN_NODE);
        self.bytes(format!("{name}\0").as_bytes());
        inside(self);
        self.word(END_NODE);
    }

    fn property(&mut self, name: &str, value: &[u8]) {
        self.word(PROPERTY);
        self.word(value.len() as u32);
        self.word(self.strings.len() as u32);
        self.strings.extend(format!("{name}\0").as_bytes());
        self.bytes(value);
    }

    fn numbers(&mut self, name: &str, numbers: &[u32]) {
        let value: Vec<u8> = numbers.iter().flat_map(|n| n.to_be_bytes()).collect();
        self.property(name, &value);
    }

    /// How many numbers the addresses and lengths of the nodes in this one have.
    fn sizes(&mut self, address: u32, length: u32) {
        self.numbers("#address-cells", &[address]);
        self.numbers("#size-cells", &[length]);
    }

    /// The device tree: a header, no reserved memory, the nodes and the properties' names.
    fn finish(mut self) -> Vec<u8> {
        self.word(END);
        const HEADER: usize = 40;
        const RESERVED: usize = 16;
        let structure = HEADER + RESERVED;
        let strings = structure + self.structure.len();
        let total = strings + self.strings.len();
        let header = [
            0xd00d_feed,
            total,
            structure,
            strings,
            HEADER,
            17,
            16,
            0,
            self.strings.len(),
            self.structure.len(),
        ];
        let header = header.iter().flat_map(|&word| (word as u32).to_be_bytes());
        let mut tree: Vec<u8> = header.collect();
        tree.resize(structure, 0);
        tree.extend(self.structure);
        tree.extend(self.strings);
        tree
    }
}

/// Call `check` with the node `device` of a device tree whose root has what `inside` writes.
fn with_device(inside: impl FnOnce(&mut Writer), check: impl FnOnce(&Node)) {
    let mut writer = Writer::default();
    writer.node("", inside);
    let bytes = writer.finish();
    let tree = Fdt::new(&bytes).expect("a device tree");
    let nodes = nodes(&tree);
    let device = nodes.iter().find(|node| node.node().name == "device");
    check(device.expect("the device"));
}

#[test]
fn nodes_come_in_order_and_know_their_path() {
    let mut writer = Writer::default();
    writer.node("", |root| {
        root.node("a", |a| {
            a.node("b", |_| ());
            a.node("c", |_| ());
        });
        root.node("d", |_| ());
    });
    let bytes = writer.finish();
    let tree = Fdt::new(&bytes).unwrap();
    let paths = nodes(&tree).into_iter().map(|node| {
        let names: Vec<&str> = node.path.iter().map(|node| node.name).collect();
        names[1..].join("/")
    });
    assert_eq!(paths.collect::<Vec<_>>(), ["", "a", "a/b", "a/c", "d"]);
}

#[test]
fn a_device_is_available_if_all_around_it_is() {
    let statuses: [(&[u8], &[u8], bool); 5] = [
        (b"okay\0", b"okay\0", true),
        (b"okay\0", b"ok\0", true),
        (b"okay\0", b"disabled\0", false),
        (b"disabled\0", b"okay\0", false),
        (b"okay\0", b"reserved\0", false),
    ];
    for (bus_has, device_has, expected) in statuses {
        let inside = |root: &mut Writer| {
            root.node("bus", |bus| {
                bus.property("status", bus_has);
                bus.node("device", |device| device.property("status", device_has));
            });
        };
        with_device(inside, |device| {
            assert_eq!(device.is_available(), expected);
        });
    }
    let inside = |root: &mut Writer| root.node("device", |_| ());
    with_device(inside, |device| assert!(device.is_available()));
}

/// A device with registers at 0x10 on a bus with `ranges`, if it has any, in a root whose
/// addresses are of 64 bits.
fn on_bus(ranges: Option<&[u32]>) -> impl FnOnce(&mut Writer) {
    move |root| {
        root.sizes(2, 2);
        root.node("bus", |bus| {
            bus.sizes(1, 1);
            if let Some(ranges) = ranges {
                bus.numbers("ranges", ranges);
            }
            bus.node("device", |device| device.numbers("reg", &[0x10, 0x20]));
        });
    }
}

#[test]
fn registers_are_where_the_buses_put_them() {
    let at = |address| {
        Ok(vec![Registers {
            address,
            length: 0x20,
        }])
    };
    with_device(on_bus(Some(&[])), |device| {
        assert_eq!(device.registers(), at(0x10));
    });
    // The second of two ranges has them.
    let ranges = [0x100, 0, 0, 0x100, 0, 1, 0x4000, 0x100];
    with_device(on_bus(Some(&ranges)), |device| {
        assert_eq!(device.registers(), at(0x1_0000_4010));
    });
}

#[test]
fn registers_that_no_range_has_whole_are_unreachable() {
    let unreachable = Err(Error::Unreachable);
    with_device(on_bus(None), |device| {
        assert_eq!(device.registers(), unreachable);
    });
    with_device(on_bus(Some(&[0, 0, 0, 0x2f])), |device| {
        assert_eq!(device.registers(), unreachable);
    });
    with_device(on_bus(Some(&[0, 0, 0])), |device| {
        assert_eq!(device.registers(), Err(Error::Malformed));
    });
}

#[test]
fn a_device_reaches_all_memory_unless_a_bus_says_otherwise() {
    with_device(on_bus(Some(&[])), |device| {
        assert_eq!(device.reach(), Ok(vec![Reach::ALL]));
    });
}

/// As a Raspberry Pi 4 and the DongshanPi One have it, and two pieces.
#[test]
fn reach_has_the_length_and_offset_of_each_range() {
    let inside = |root: &mut Writer| {
        root.sizes(2, 1);
        root.node("bus", |bus| {
            bus.sizes(1, 1);
            let ranges = [
                [0xc000_0000, 0, 0, 0x3c00_0000],
                [0, 1, 0x2000_0000, 0x800_0000],
            ];
            bus.numbers("dma-ranges", ranges.as_flattened());
            bus.node("device", |_| ());
        });
    };
    let expected = vec![
        Reach {
            device: 0xc000_0000,
            memory: 0,
            length: 0x3c00_0000,
        },
        Reach {
            device: 0,
            memory: 0x1_2000_0000,
            length: 0x800_0000,
        },
    ];
    with_device(inside, |device| assert_eq!(device.reach(), Ok(expected)));
}

#[test]
fn reach_goes_through_every_bus() {
    let inside = |root: &mut Writer| {
        root.sizes(1, 1);
        root.node("outer", |outer| {
            outer.sizes(1, 1);
            outer.numbers("dma-ranges", &[0x1000, 0x8000_0000, 0x1000]);
            outer.node("inner", |inner| {
                inner.sizes(1, 1);
                // Half of it is before what the outer bus passes on.
                inner.numbers("dma-ranges", &[0, 0x800, 0x1000]);
                inner.node("device", |_| ());
            });
        });
    };
    let expected = vec![Reach {
        device: 0x800,
        memory: 0x8000_0000,
        length: 0x800,
    }];
    with_device(inside, |device| assert_eq!(device.reach(), Ok(expected)));
}

#[test]
fn reach_ends_with_the_devices_addresses() {
    let reach = Reach {
        device: 0xf000_0000,
        memory: 0x1000,
        length: 0x2000_0000,
    };
    let length = 0x1000_0000;
    assert_eq!(reach.within(32), Some(Reach { length, ..reach }));
    assert_eq!(reach.within(33), Some(reach));
    assert_eq!(reach.within(64), Some(reach));
    assert_eq!(reach.within(31), None);
    assert_eq!(Reach::ALL.within(64), Some(Reach::ALL));
}

#[test]
fn the_nearest_node_says_whether_a_device_is_coherent() {
    let said = |root: Option<&str>, bus: Option<&str>| {
        let mut is_coherent = None;
        let inside = |writer: &mut Writer| {
            root.iter().for_each(|name| writer.property(name, &[]));
            writer.node("bus", |writer| {
                bus.iter().for_each(|name| writer.property(name, &[]));
                writer.node("device", |_| ());
            });
        };
        with_device(inside, |device| is_coherent = device.is_coherent());
        is_coherent
    };
    assert_eq!(said(None, None), None);
    assert_eq!(said(Some("dma-coherent"), None), Some(true));
    let nearest = said(Some("dma-coherent"), Some("dma-noncoherent"));
    assert_eq!(nearest, Some(false));
}

/// Which controller each interrupt of a device goes to, and its numbers there.
fn interrupts(inside: impl FnOnce(&mut Writer)) -> Vec<(String, Vec<u32>)> {
    let mut found = Vec::new();
    with_device(inside, |device| {
        let interrupts = device.interrupts();
        let named = interrupts.iter().map(|interrupt| {
            (
                interrupt.controller.name.into(),
                interrupt.numbers().collect(),
            )
        });
        found = named.collect();
    });
    found
}

/// An interrupt controller with the phandle `phandle`, whose interrupts are `cells` numbers.
fn controller(writer: &mut Writer, name: &str, phandle: u32, cells: u32) {
    writer.node(name, |controller| {
        controller.numbers("phandle", &[phandle]);
        controller.numbers("#interrupt-cells", &[cells]);
        controller.property("interrupt-controller", &[]);
    });
}

#[test]
fn interrupts_go_to_the_nearest_parent_named() {
    let found = interrupts(|root| {
        root.numbers("interrupt-parent", &[1]);
        controller(root, "first", 1, 1);
        controller(root, "second", 2, 3);
        root.node("bus", |bus| {
            bus.numbers("interrupt-parent", &[2]);
            bus.node("device", |device| {
                device.numbers("interrupts", &[0, 5, 4, 0, 6, 1]);
            });
        });
    });
    let second = |numbers: [u32; 3]| ("second".to_string(), numbers.to_vec());
    assert_eq!(found, [second([0, 5, 4]), second([0, 6, 1])]);
}

#[test]
fn extended_interrupts_name_their_controllers() {
    let found = interrupts(|root| {
        controller(root, "first", 1, 1);
        controller(root, "second", 2, 2);
        root.node("device", |device| {
            device.numbers("interrupts", &[9]);
            device.numbers("interrupts-extended", &[2, 7, 8, 1, 3]);
        });
    });
    let expected = [("second", vec![7, 8]), ("first", vec![3])];
    assert_eq!(
        found,
        expected.map(|(name, numbers)| (name.to_string(), numbers))
    );
}

#[test]
fn interrupts_behind_a_map_are_none() {
    let found = interrupts(|root| {
        root.numbers("interrupt-parent", &[1]);
        controller(root, "first", 1, 1);
        root.node("bus", |bus| {
            bus.numbers("#interrupt-cells", &[1]);
            bus.numbers("interrupt-map", &[]);
            bus.node("device", |device| device.numbers("interrupts", &[1]));
        });
    });
    assert_eq!(found, []);
}
